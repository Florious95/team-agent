//!
//! leader::start — leader_start_plan / leader_session_name(派生 tmux session 名)。
//! Managed launch windows: first leader keeps provider_wire; later live
//! leaders in the same A-22 session get a unique suffix so attach targets
//! SESSION:WINDOW without claude_code collisions. state.json records every
//! live pane in leader_receiver.bound_panes and does not overwrite the first
//! pane_id.

use std::collections::BTreeMap;
use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
#[cfg(unix)]
use super::attach_events::{Signals, WrapperPipe};
#[cfg(not(unix))]
struct WrapperPipe { path: PathBuf }
use std::time::Duration;

#[cfg(target_os = "linux")]
use std::os::fd::AsRawFd;
#[cfg(unix)]
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};

use crate::model::pane_authority_refusal as pane_refusal;
use crate::provider::{get_adapter, Provider};
use crate::tmux_backend::TmuxBackend;
use crate::transport::{
    CaptureRange, PaneId, PaneInfo, PaneLiveness, SessionName, SpawnResult, Target, Transport,
    TransportError, WindowName,
};

use super::helpers::{
    provider_wire, resolve_workspace_for_hash, sanitize_session_folder, sha1_hex_prefix,
};
use super::owner_bind::leader_identity_context;
use super::{
    LeaderError, LeaderIdentity, LeaderLaunchOutcome, LeaderLaunchSocket, LeaderLaunchStatus,
    LeaderStartMode, LeaderStartPlan,
};

#[cfg(unix)]
#[path = "rpc.rs"]
pub(crate) mod rpc;

// ── leader::start — leader_start_plan / session 名 ──

pub(crate) struct PreparedLeaderStart {
    plan: LeaderStartPlan,
    ambient_authority: Option<VerifiedAmbientPaneAuthority>,
    reservation: Option<crate::state::persist::RuntimeLock>,
}

#[derive(Clone, Copy)]
enum ManagedClientAttachMode {
    AttachSession,
    SwitchClient,
    PiRpc,
}

impl PreparedLeaderStart {
    pub(crate) fn plan(&self) -> &LeaderStartPlan {
        &self.plan
    }
}

pub(crate) enum PrepareLeaderStartError {
    PaneAuthorityRefused(pane_refusal::PaneAuthorityRefusal),
    Leader(LeaderError),
}

impl PrepareLeaderStartError {
}

impl From<LeaderError> for PrepareLeaderStartError {
    fn from(error: LeaderError) -> Self {
        Self::Leader(error)
    }
}



#[expect(clippy::too_many_arguments, reason = "match the leader start interface with nested attach policy")]
#[expect(clippy::result_large_err, reason = "LeaderError exposes PromptError by value")]
pub(crate) fn prepare_leader_start_with_nested_attach(
    provider: Provider,
    provider_args: &[String],
    workspace: &Path,
    attach_existing: bool,
    confirm_attach: bool,
    attach_session: Option<&SessionName>,
    external_leader: bool,
    allow_nested_attach: bool,
) -> Result<PreparedLeaderStart, PrepareLeaderStartError> {
    if provider == Provider::Agy && !attach_existing {
        super::prompt::check_agy_args(provider_args).map_err(LeaderError::from)?;
    }
    let explicit_external_path = external_leader || attach_existing || attach_session.is_some();
    let state_external_path = workspace_state_uses_external_leader(workspace);
    let managed_reentry = !explicit_external_path && !state_external_path
        && crate::state::caller::resolve(workspace).is_ok_and(|caller| caller.managed_team.is_some());
    let (ambient_authority, managed_client_attach_mode, managed_exec_provider) =
        if explicit_external_path || state_external_path {
            (ambient_pane_authority_preflight(workspace)?, None, false)
        } else {
            managed_launcher_ambient_route(provider, provider_args, workspace, allow_nested_attach, managed_reentry)?
        };
    // Allocate before rendering argv/MCP; serialize cold starts until the
    // first receiver exists, then release the reservation before attaching.
    let independent = !(explicit_external_path || managed_exec_provider && managed_reentry);
    let reservation = if independent {
        Some(crate::state::persist::reserve_leader_launch(workspace).map_err(LeaderError::from)?)
    } else { None };
    let plan = leader_start_plan_with_ambient_authority(
        provider,
        provider_args,
        workspace,
        attach_existing,
        confirm_attach,
        attach_session,
        LeaderStartRoute {
            external_leader,
            in_tmux: ambient_authority.is_some(),
            managed_client_attach_mode,
            managed_exec_provider,
            allow_nested_attach,
            independent,
        },
    )?;
    Ok(PreparedLeaderStart {
        plan,
        ambient_authority,
        reservation,
    })
}

#[expect(clippy::result_large_err, reason = "LeaderError exposes PromptError by value")]
pub(crate) fn leader_start_plan_after_ambient_authority_check(
    provider: Provider,
    provider_args: &[String],
    workspace: &Path,
    attach_existing: bool,
    confirm_attach: bool,
    attach_session: Option<&SessionName>,
    external_leader: bool,
) -> Result<LeaderStartPlan, LeaderError> {
    let in_tmux = std::env::var_os("TMUX").is_some();
    let explicit_external_path = external_leader || attach_existing || attach_session.is_some();
    let managed_client_attach_mode = (!explicit_external_path).then_some(if in_tmux {
        ManagedClientAttachMode::SwitchClient
    } else {
        ManagedClientAttachMode::AttachSession
    });
    leader_start_plan_with_ambient_authority(
        provider,
        provider_args,
        workspace,
        attach_existing,
        confirm_attach,
        attach_session,
        LeaderStartRoute {
            external_leader,
            in_tmux,
            managed_client_attach_mode,
            managed_exec_provider: false,
            allow_nested_attach: false,
            independent: false,
        },
    )
}

#[expect(clippy::result_large_err, reason = "LeaderError exposes PromptError by value")]
pub(super) fn allocate_leader_identity(
    teams: Option<&serde_json::Map<String, serde_json::Value>>,
    reuse_team: Option<&str>,
) -> Result<(crate::model::ids::TeamKey, crate::model::ids::LeaderSessionUuid), LeaderError> {
    loop {
        let uuid = crate::station::seat_store::random_instance().map_err(LeaderError::Start)?;
        let team = match reuse_team {
            Some(key) => key.to_owned(),
            None => {
                let key = format!("leader-{}", &uuid[..16]);
                if teams.is_some_and(|rows| rows.contains_key(&key)) { continue; }
                key
            }
        };
        return Ok((crate::model::ids::TeamKey::new(team), crate::model::ids::LeaderSessionUuid::new(uuid)));
    }
}

struct LeaderStartRoute {
    external_leader: bool,
    in_tmux: bool,
    managed_client_attach_mode: Option<ManagedClientAttachMode>,
    managed_exec_provider: bool,
    allow_nested_attach: bool,
    independent: bool,
}

#[expect(clippy::result_large_err, reason = "LeaderError exposes PromptError by value")]
fn leader_start_plan_with_ambient_authority(
    provider: Provider,
    provider_args: &[String],
    workspace: &Path,
    attach_existing: bool,
    confirm_attach: bool,
    attach_session: Option<&SessionName>,
    route: LeaderStartRoute,
) -> Result<LeaderStartPlan, LeaderError> {
    let LeaderStartRoute {
        external_leader, in_tmux, managed_client_attach_mode,
        managed_exec_provider, allow_nested_attach, independent,
    } = route;
    if attach_session.is_some() && !confirm_attach {
        return Err(LeaderError::Start(
            "--attach-session requires --confirm".to_string(),
        ));
    }
    let adapter = get_adapter(provider);
    if !adapter.is_installed() {
        let command_name = provider_command_name(provider);
        return Err(LeaderError::Start(format!(
            "Provider {} command '{}' not found",
            provider_wire(provider),
            command_name
        )));
    }
    let state = crate::state::persist::load_runtime_state_without_migrations(workspace)?;
    if !state.is_object() {
        return Err(LeaderError::Start("runtime state must be a JSON object".into()));
    }
    let bound = if managed_exec_provider && !independent {
        Some(crate::state::caller::from_state(&state).ok()
            .and_then(|caller| caller.managed_team)
            .ok_or_else(|| LeaderError::Start(crate::state::caller::LOST.into()))?)
    } else { None };
    let mut identity = leader_identity_context(workspace, bound.as_deref(), Some(&state))?;
    let rpc = matches!(
        managed_client_attach_mode,
        Some(ManagedClientAttachMode::PiRpc)
    );
    if independent {
        let raw = &state;
        let teams = raw.get("teams").and_then(serde_json::Value::as_object);
        let first_key = teams.filter(|t| t.len() == 1 && !t.contains_key("current"))
            .and_then(|t| t.keys().next()).map(String::as_str).unwrap_or("current");
        let primary = teams.and_then(|t| t.get(first_key)).unwrap_or(raw);
        let owner_live = (primary["team_owner"].is_object() || primary["leader_receiver"]["status"]=="attached")
            && super::lease::observed_bound_leader_live(primary)? != Some(false);
        let retired = rpc
            && primary["status"]
                .as_str()
                .is_some_and(crate::state::projection::team_status_is_terminal);
        let reuse_team =
            (!owner_live && !retired && !first_key.starts_with("leader-")).then_some(first_key);
        (identity.team_id, identity.leader_session_uuid) =
            allocate_leader_identity(teams, reuse_team)?;
        identity.leader_session_uuid_source = super::LeaderSessionUuidSource::Generated;
    }
    let state = Some(state);
    let external_path = !rpc
        && (external_leader
            || attach_existing
            || attach_session.is_some()
            || state
                .as_ref()
                .is_some_and(crate::state::projection::state_is_external_leader));
    // 0.3.28 Step 2: managed mode now uses the SAME dedicated leader session
    // as the external path (`team-agent-leader-<provider>-<folder>-<sha1[:8]>`)
    // — Python parity. Pre-0.3.28 the managed branch used
    // `managed_team_session_name(identity) = team-<team_id>` which is the
    // worker session — that co-location is the structural root of
    // E49/E51/E53/E57-3/E60.
    // A-22: managed mode reuses a live provider leader session by prefix;
    // when no candidate exists, it falls back to a per-launch nonce. The
    // external/attach paths keep the stable workspace-keyed name because a
    // nonce would break `--attach-session` reattach.
    let session_name = if external_path {
        attach_session
            .cloned()
            .or_else(|| Some(leader_session_name(provider, workspace)))
    } else {
        Some(managed_leader_session_for_launch(provider, workspace))
    };
    if !in_tmux {
        ensure_tmux_installed()?;
    }
    let existing_session =
        if external_path && !in_tmux && !attach_existing && attach_session.is_none() {
            match session_name.as_ref() {
                Some(session) => tmux_session_exists(workspace, session)?,
                None => false,
            }
        } else {
            false
        };
    let mode = if managed_exec_provider {
        LeaderStartMode::ExecProvider
    } else if !external_path {
        LeaderStartMode::ManagedTmuxClient
    } else if in_tmux {
        LeaderStartMode::ExecProvider
    } else if attach_existing || attach_session.is_some() || existing_session {
        LeaderStartMode::AttachExisting
    } else {
        LeaderStartMode::NewTmuxSession
    };
    let leader_env = leader_env_for_identity(provider, &identity);
    // First managed leader keeps `provider_wire` (`claude_code`). A second
    // live leader in the same A-22 session gets a nonce suffix so attach
    // targets a unique `SESSION:WINDOW` instead of colliding.
    let managed_window = match (mode, session_name.as_ref()) {
        (LeaderStartMode::ManagedTmuxClient | LeaderStartMode::NewTmuxSession, Some(session)) => {
            Some(managed_leader_window_for_launch(
                provider, workspace, session,
            ))
        }
        _ => None,
    };
    let configured_prompt = if mode == LeaderStartMode::AttachExisting {
        None
    } else {
        super::prompt::load().map_err(|error| error.for_provider(provider))?
    };
    let mut leader_prompt = configured_prompt
        .as_ref()
        .map(|stored| stored.metadata(provider));
    let mut pi_routed_argv = None;
    let mut session_capture = None;
    let leader_mcp_config = || -> Result<crate::provider::McpConfig, LeaderError> {
        let config = adapter.mcp_config(crate::model::enums::AuthMode::Subscription)
            .map_err(|e| LeaderError::Start(e.to_string()))?;
        let team = identity.team_id.as_str();
        Ok(crate::lifecycle::launch::resolve_mcp_config(config, workspace, "leader", team))
    };
    let mut provider_argv = if provider == Provider::Pi && mode != LeaderStartMode::AttachExisting {
        let parsed = crate::lifecycle::launch::pi_mcp::parse_pi_leader_args(provider_args)
            .map_err(|error| LeaderError::Start(error.to_string()))?;
        if parsed.rpc != rpc {
            return Err(LeaderError::Start(
                "Pi RPC needs a dedicated managed pane".into(),
            ));
        }
        let mcp_config = leader_mcp_config()?;
        let contract = crate::lifecycle::worker_command_context::compile_pi_leader_system_prompt();
        let prompt = if let Some(stored) = configured_prompt.as_ref() {
            // The RPC materializer validates and inserts its one route. The
            // legacy route still needs explicit prompt conflict checking.
            let mut routed = vec!["pi".to_string()];
            if !rpc {
                crate::provider::argv_route::apply(provider, &mut routed)
                    .map_err(|error| LeaderError::Start(error.to_string()))?;
            }
            let combined =
                super::prompt::compose_pi_contract(&contract, &routed, &stored.text, &stored.path)?;
            pi_routed_argv = Some(routed);
            combined
        } else {
            contract
        };
        let team_mcp_tools = ["send_message", "report_result", "get_team_status"];
        let spawned_at = chrono::Utc::now().to_rfc3339();
        let request = crate::lifecycle::launch::pi_mcp::PiMaterializeRequest {
            workspace,
            team_id: identity.team_id.as_str(),
            agent_id: "leader",
            model: parsed.model.as_deref(),
            effort: parsed.effort,
            system_prompt: &prompt,
            team_mcp_tools: &team_mcp_tools,
            mcp_config: &mcp_config,
            session_scope: crate::lifecycle::launch::pi_mcp::pi_leader_session_scope(
                provider_args,
                external_path,
                allow_nested_attach,
            ),
            session_dir: parsed.session_dir.as_deref(),
        };
        let command = if rpc {
            crate::lifecycle::launch::pi_mcp::materialize_pi_plan_with_args(
                request,
                &["--mode".into(), "rpc".into()],
                true,
            )
        } else {
            crate::lifecycle::launch::pi_mcp::materialize_pi_plan(request)
        }
        .map_err(|error| LeaderError::Start(error.to_string()))?;
        session_capture = Some(crate::provider::CaptureSessionContext {
            agent_id: "leader".into(),
            spawn_cwd: resolve_workspace_for_hash(workspace),
            pane_id: None,
            pane_pid: None,
            spawned_at: Some(spawned_at),
            expected_session_id: command.expected_session_id,
            provider_projects_root: command.provider_projects_root,
        });
        command.argv
    } else if mode == LeaderStartMode::AttachExisting
        && matches!(provider, Provider::Pi | Provider::Agy)
    {
        Vec::new()
    } else {
        provider_command_argv(provider, provider_args)
    };
    if mode != LeaderStartMode::AttachExisting && (!rpc || provider == Provider::Codex) {
        if let Some(routed) = pi_routed_argv {
            provider_argv.splice(1..1, routed.into_iter().skip(1));
        } else {
            crate::provider::argv_route::apply(provider, &mut provider_argv)
                .map_err(|error| LeaderError::Start(error.to_string()))?;
            if matches!(provider, Provider::Claude | Provider::ClaudeCode | Provider::Codex) {
                super::prompt::inject_operating_preamble(provider, &mut provider_argv)?;
            }
            if provider == Provider::Agy {
                super::prompt::check_agy_args(&provider_argv)?;
                let session = session_name.as_ref().ok_or_else(|| {
                    LeaderError::Start("Antigravity leader session missing".into())
                })?;
                leader_prompt = Some(super::prompt::agy_prompt(
                    &mut provider_argv,
                    session.as_str(),
                    &resolve_workspace_for_hash(workspace),
                    configured_prompt.as_ref(),
                    None,
                )?);
            } else if let Some(stored) = configured_prompt.as_ref() {
                super::prompt::inject(provider, &mut provider_argv, &stored.text, &stored.path)?;
            }
        }
        if matches!(provider, Provider::Claude | Provider::ClaudeCode | Provider::Codex) {
            let config = leader_mcp_config()?;
            let server = &config.raw["team_orchestrator"];
            if provider == Provider::Codex {
                // Select names, not values: tmux mints the pane identity after
                // planning. A login shell would reorder the wrapper PATH.
                let mut allowed = vec!["TMUX", "TMUX_PANE", "TERM", "COLORTERM", "NO_COLOR",
                    "USER", "LOGNAME", "SHELL", "LANG", "LC_ALL", "LC_CTYPE"];
                allowed.extend(leader_env.keys().map(String::as_str));
                let mut overrides = vec![
                    "-c".into(), "shell_environment_policy.inherit=\"all\"".into(),
                    "-c".into(), format!("shell_environment_policy.include_only={}", serde_json::json!(allowed)),
                    "-c".into(), "allow_login_shell=false".into(),
                ];
                for field in ["command", "args"] {
                    overrides.extend(["-c".to_string(), format!("mcp_servers.team_orchestrator.{field}={}", server[field])]);
                }

                provider_argv.splice(1..1, overrides);
            } else {
                // Claude accepts inline JSON as one argv item. Planning needn't
                // write a file, and a concurrent launch can't replace this binding.
                provider_argv.splice(1..1, ["--mcp-config".into(), serde_json::json!({"mcpServers":config.raw}).to_string()]);
            }
        }
    }
    let argv = start_argv(
        mode,
        &provider_argv,
        workspace,
        session_name.as_ref(),
        managed_window.as_ref(),
        managed_client_attach_mode,
    )?;
    let plan_session_name = if mode == LeaderStartMode::ExecProvider && !external_path {
        None
    } else {
        session_name
    };
    let plan_env = if mode == LeaderStartMode::ExecProvider && !rpc {
        merged_exec_env(&leader_env)
    } else {
        leader_env.clone()
    };
    Ok(LeaderStartPlan {
        mode,
        provider,
        workspace: resolve_workspace_for_hash(workspace),
        socket: LeaderLaunchSocket::Workspace,
        session_name: plan_session_name,
        argv,
        provider_argv,
        leader_prompt,
        session_capture,
        // 0.3.28 Step 2: leader window inside the dedicated leader session is
        // named after the provider wire (e.g. `claude_code`), never the
        // literal string `leader`. Occupied names get a per-launch suffix.
        leader_window: managed_window,
        is_external_leader: external_path,
        leader_env: plan_env,
        identity: Some(identity),
        detached: false,
    })
}

pub(crate) fn leader_env_for_identity(
    provider: Provider,
    _identity: &LeaderIdentity,
) -> BTreeMap<String, String> {
    let mut leader_env = BTreeMap::new();
    if provider == Provider::Codex {
        // A reused tmux server may have different provider and runtime roots.
        let roots = ["HOME", "TMPDIR", "TMUX_TMPDIR", "TEAM_AGENT_AGENDA_RUNTIME_DIR",
            "PI_CODING_AGENT_DIR", "PI_CODING_AGENT_SESSION_DIR", "CODEX_HOME",
            "CODEX_SQLITE_HOME", "CODEX_LOG_DIR", "CODEX_PROXY_ENV"];
        leader_env.extend(roots.into_iter().filter_map(|name| std::env::var(name).ok().map(|v| (name.into(), v))));
    }
    if provider == Provider::Copilot {
        leader_env.insert(
            "COPILOT_DISABLE_TERMINAL_TITLE".to_string(),
            "1".to_string(),
        );
    }
    // Managed providers run after `sh -lc`; restore the launcher's native
    // executable lookup path at invocation, not just in the tmux client env.
    if let Some(path) = std::env::var_os("PATH").and_then(|path| path.into_string().ok()) {
        leader_env.insert("PATH".to_string(), path);
    }
    leader_env
}

#[expect(clippy::result_large_err, reason = "LeaderError exposes PromptError by value")]
pub(crate) fn execute_prepared_leader_start(
    prepared: &mut PreparedLeaderStart,
    workspace: &Path,
) -> Result<LeaderLaunchOutcome, LeaderError> {
    let reservation = prepared.reservation.take();
    if reservation.is_some() && matches!(prepared.plan.mode, LeaderStartMode::ManagedTmuxClient | LeaderStartMode::NewTmuxSession) {
        return execute_managed_leader_plan_attempt(&prepared.plan, workspace, true, reservation);
    }
    if let Some(reservation) = reservation {
        return execute_with_launch_reservation(
            &prepared.plan, workspace, prepared.ambient_authority.as_ref(), Some(reservation),
        );
    }
    execute_leader_plan_after_ambient_authority(&prepared.plan, workspace, prepared.ambient_authority.as_ref())
}

#[expect(clippy::result_large_err, reason = "LeaderError exposes PromptError by value")]
fn execute_leader_plan_after_ambient_authority(
    plan: &LeaderStartPlan,
    workspace: &Path,
    ambient_authority: Option<&VerifiedAmbientPaneAuthority>,
) -> Result<LeaderLaunchOutcome, LeaderError> {
    execute_with_launch_reservation(plan, workspace, ambient_authority, None)
}

#[expect(clippy::result_large_err, reason = "LeaderError exposes PromptError by value")]
fn execute_with_launch_reservation(
    plan: &LeaderStartPlan,
    workspace: &Path,
    ambient_authority: Option<&VerifiedAmbientPaneAuthority>,
    reservation: Option<crate::state::persist::RuntimeLock>,
) -> Result<LeaderLaunchOutcome, LeaderError> {
    if matches!(
        plan.mode,
        LeaderStartMode::ManagedTmuxClient | LeaderStartMode::NewTmuxSession
    ) {
        return execute_managed_leader_plan(plan, workspace);
    }
    if plan.mode == LeaderStartMode::ExecProvider {
        let authority = ambient_authority.ok_or_else(|| {
            LeaderError::Validation("exec provider ambient pane authority missing".to_string())
        })?;
        persist_exec_provider_leader_binding(plan, workspace, authority, plan.is_external_leader)?;
    }
    drop(reservation); // An independent in-pane start has now published its receiver.
    // Attaching a client to an existing session is navigation, not an ownership claim.
    let process = run_leader_argv(&plan.argv, &plan.leader_env, plan, workspace, None)?;
    let code = process.status.code();
    if !process.status.success() {
        return Err(LeaderError::Start(leader_launcher_failure(&process)));
    }
    Ok(LeaderLaunchOutcome {
        status: LeaderLaunchStatus::Exited,
        exit_code: code,
        session_name: plan.session_name.clone(),
        reason: None,
    })
}

struct VerifiedAmbientPaneAuthority {
    observed: PaneInfo,
    endpoint: String,
}

fn workspace_state_uses_external_leader(workspace: &Path) -> bool {
    crate::state::persist::load_runtime_state_without_migrations(workspace)
        .ok()
        .as_ref()
        .is_some_and(crate::state::projection::state_is_external_leader)
}

#[expect(clippy::result_large_err, reason = "LeaderError exposes PromptError by value")]
fn ambient_pane_authority_preflight(
    workspace: &Path,
) -> Result<Option<VerifiedAmbientPaneAuthority>, PrepareLeaderStartError> {
    let Some(tmux) = std::env::var_os("TMUX") else {
        return Ok(None);
    };
    let tmux = tmux.into_string().map_err(|_| {
        PrepareLeaderStartError::PaneAuthorityRefused(ambient_tmux_endpoint_refusal(
            workspace,
            pane_refusal::AmbientTmuxEndpointUnavailableCause::TmuxValueNotUnicode,
        ))
    })?;
    verified_ambient_pane_authority(workspace, &tmux)
        .map(Some)
        .map_err(PrepareLeaderStartError::PaneAuthorityRefused)
}

#[expect(clippy::result_large_err, reason = "LeaderError exposes PromptError by value")]
fn managed_launcher_ambient_route(
    provider: Provider,
    provider_args: &[String],
    workspace: &Path,
    allow_nested_attach: bool,
    managed_reentry: bool,
) -> Result<
    (
        Option<VerifiedAmbientPaneAuthority>,
        Option<ManagedClientAttachMode>,
        bool,
    ),
    PrepareLeaderStartError,
> {
    let isolated = || (None, Some(ManagedClientAttachMode::AttachSession), false);
    let authority = match ambient_pane_authority_preflight(workspace) {
        Ok(Some(authority)) => authority,
        Ok(None) => return Ok(isolated()),
        Err(PrepareLeaderStartError::PaneAuthorityRefused(_)) if !allow_nested_attach => {
            // An inherited tuple cannot authorize adoption, but an ordinary
            // managed launch can still create its own workspace pane. Keep
            // explicit external/attach and nested-attach intent fail-closed.
            return Ok(isolated());
        }
        Err(error) => return Err(error),
    };
    if managed_reentry
        || (provider == Provider::Pi && provider_args.is_empty() && !allow_nested_attach)
    {
        // Only verified current-pane authority permits replacing the caller.
        return Ok((Some(authority), None, true));
    }
    let target_endpoint = crate::tmux_backend::socket_path_for_workspace(workspace);
    let same_server = target_endpoint.as_ref().is_some_and(|target| {
        let observed = Path::new(&authority.endpoint)
            .canonicalize()
            .unwrap_or_else(|_| PathBuf::from(&authority.endpoint));
        let target = target.canonicalize().unwrap_or_else(|_| target.clone());
        observed == target
    });
    if same_server {
        return Ok((
            Some(authority),
            Some(ManagedClientAttachMode::SwitchClient),
            false,
        ));
    }
    if allow_nested_attach {
        return Ok((
            Some(authority),
            Some(ManagedClientAttachMode::AttachSession),
            false,
        ));
    }
    // Do not switch/adopt the unrelated server. The existing managed attach
    // child clears TMUX/TMUX_PANE without changing the caller's environment.
    Ok(isolated())
}

fn validated_ambient_tmux_endpoint(
    workspace: &Path,
    tmux: &str,
) -> Result<String, pane_refusal::PaneAuthorityRefusal> {
    let tuple = tmux.split(',').map(str::trim).collect::<Vec<_>>();
    let [endpoint, server_pid, session_index] = tuple.as_slice() else {
        return Err(ambient_tmux_endpoint_refusal(
            workspace,
            pane_refusal::AmbientTmuxEndpointUnavailableCause::TmuxTupleFieldCountInvalid,
        ));
    };
    if endpoint.is_empty() {
        return Err(ambient_tmux_endpoint_refusal(
            workspace,
            pane_refusal::AmbientTmuxEndpointUnavailableCause::EndpointMissing,
        ));
    }
    if !Path::new(endpoint).is_absolute() {
        return Err(ambient_tmux_endpoint_refusal(
            workspace,
            pane_refusal::AmbientTmuxEndpointUnavailableCause::EndpointNotAbsolute,
        ));
    }
    if server_pid.parse::<u32>().is_err() {
        return Err(ambient_tmux_endpoint_refusal(
            workspace,
            pane_refusal::AmbientTmuxEndpointUnavailableCause::ServerPidInvalid,
        ));
    }
    if session_index.parse::<u32>().is_err() {
        return Err(ambient_tmux_endpoint_refusal(
            workspace,
            pane_refusal::AmbientTmuxEndpointUnavailableCause::SessionIndexInvalid,
        ));
    }
    Ok((*endpoint).to_string())
}

fn verified_ambient_pane_authority(
    workspace: &Path,
    tmux: &str,
) -> Result<VerifiedAmbientPaneAuthority, pane_refusal::PaneAuthorityRefusal> {
    let requested_workspace = resolve_workspace_for_hash(workspace);
    let endpoint = validated_ambient_tmux_endpoint(workspace, tmux)?;
    let pane_id = match std::env::var_os("TMUX_PANE") {
        None => {
            return Err(pane_refusal::PaneAuthorityRefusal::new(
                pane_refusal::PaneAuthorityRefusalFacts::AmbientPaneIdUnavailable(
                    pane_refusal::AmbientPaneIdUnavailableFacts {
                        requested_workspace,
                        observed_pane_id: pane_refusal::UnavailablePaneAuthorityFact::new(
                            pane_refusal::AmbientPaneIdUnavailableCause::EnvironmentValueMissing,
                        ),
                        endpoint,
                    },
                ),
            ));
        }
        Some(value) => match value.into_string() {
            Ok(value) if value.trim().is_empty() => {
                return Err(pane_refusal::PaneAuthorityRefusal::new(
                    pane_refusal::PaneAuthorityRefusalFacts::AmbientPaneIdUnavailable(
                        pane_refusal::AmbientPaneIdUnavailableFacts {
                            requested_workspace,
                            observed_pane_id: pane_refusal::UnavailablePaneAuthorityFact::new(
                                pane_refusal::AmbientPaneIdUnavailableCause::EnvironmentValueEmpty,
                            ),
                            endpoint,
                        },
                    ),
                ));
            }
            Ok(value) => PaneId::new(value.trim().to_string()),
            Err(_) => {
                return Err(pane_refusal::PaneAuthorityRefusal::new(
                    pane_refusal::PaneAuthorityRefusalFacts::AmbientPaneIdUnavailable(
                        pane_refusal::AmbientPaneIdUnavailableFacts {
                            requested_workspace,
                            observed_pane_id: pane_refusal::UnavailablePaneAuthorityFact::new(
                                pane_refusal::AmbientPaneIdUnavailableCause::EnvironmentValueNotUnicode,
                            ),
                            endpoint,
                        },
                    ),
                ));
            }
        },
    };
    let observed = current_tmux_pane_info(&pane_id, &endpoint).map_err(|error| {
        let cause = match error {
            CurrentTmuxPaneInfoError::QueryFailed => {
                pane_refusal::AmbientPaneWorkspaceUnavailableCause::PaneQueryFailed
            }
            CurrentTmuxPaneInfoError::PaneNotFound => {
                pane_refusal::AmbientPaneWorkspaceUnavailableCause::PaneNotFound
            }
        };
        pane_refusal::PaneAuthorityRefusal::new(
            pane_refusal::PaneAuthorityRefusalFacts::AmbientPaneWorkspaceUnavailable(
                pane_refusal::AmbientPaneWorkspaceUnavailableFacts {
                    requested_workspace: requested_workspace.clone(),
                    observed_pane_id: pane_id.as_str().to_string(),
                    observed_pane_workspace: pane_refusal::UnavailablePaneAuthorityFact::new(cause),
                    endpoint: endpoint.clone(),
                },
            ),
        )
    })?;
    let pane_workspace = observed.current_path.clone().ok_or_else(|| {
        pane_refusal::PaneAuthorityRefusal::new(
            pane_refusal::PaneAuthorityRefusalFacts::AmbientPaneWorkspaceUnavailable(
                pane_refusal::AmbientPaneWorkspaceUnavailableFacts {
                    requested_workspace: requested_workspace.clone(),
                    observed_pane_id: pane_id.as_str().to_string(),
                    observed_pane_workspace: pane_refusal::UnavailablePaneAuthorityFact::new(
                        pane_refusal::AmbientPaneWorkspaceUnavailableCause::CurrentPathMissing,
                    ),
                    endpoint: endpoint.clone(),
                },
            ),
        )
    })?;
    let caller_tty = caller_controlling_tty().map_err(|cause| {
        pane_refusal::PaneAuthorityRefusal::new(
            pane_refusal::PaneAuthorityRefusalFacts::CallerControllingTtyUnavailable(
                pane_refusal::CallerControllingTtyUnavailableFacts {
                    requested_workspace: requested_workspace.clone(),
                    observed_pane_id: pane_id.as_str().to_string(),
                    endpoint: endpoint.clone(),
                    caller_controlling_tty: pane_refusal::UnavailablePaneAuthorityFact::new(cause),
                },
            ),
        )
    })?;
    let pane_tty_path = observed.tty.as_deref().ok_or_else(|| {
        pane_refusal::PaneAuthorityRefusal::new(
            pane_refusal::PaneAuthorityRefusalFacts::ObservedPaneTtyUnavailable(
                pane_refusal::ObservedPaneTtyUnavailableFacts {
                    requested_workspace: requested_workspace.clone(),
                    observed_pane_id: pane_id.as_str().to_string(),
                    endpoint: endpoint.clone(),
                    observed_pane_tty: pane_refusal::UnavailablePaneAuthorityFact::new(
                        pane_refusal::ObservedPaneTtyUnavailableCause::PaneTtyMissing,
                    ),
                },
            ),
        )
    })?;
    let pane_tty = pane_tty_device(pane_tty_path).map_err(|cause| {
        pane_refusal::PaneAuthorityRefusal::new(
            pane_refusal::PaneAuthorityRefusalFacts::ObservedPaneTtyUnavailable(
                pane_refusal::ObservedPaneTtyUnavailableFacts {
                    requested_workspace: requested_workspace.clone(),
                    observed_pane_id: pane_id.as_str().to_string(),
                    endpoint: endpoint.clone(),
                    observed_pane_tty: pane_refusal::UnavailablePaneAuthorityFact::new(cause),
                },
            ),
        )
    })?;
    if caller_tty != pane_tty {
        return Err(pane_refusal::PaneAuthorityRefusal::new(
            pane_refusal::PaneAuthorityRefusalFacts::PaneTtyMismatch(
                pane_refusal::PaneTtyMismatchFacts {
                    requested_workspace,
                    observed_pane_id: pane_id.as_str().to_string(),
                    endpoint,
                    caller_controlling_tty: caller_tty,
                    observed_pane_tty: pane_tty,
                },
            ),
        ));
    }
    if !crate::messaging::leader_channel::path_is_in_workspace(&pane_workspace, workspace) {
        return Err(pane_refusal::PaneAuthorityRefusal::new(
            pane_refusal::PaneAuthorityRefusalFacts::PaneWorkspaceMismatch(
                pane_refusal::PaneWorkspaceMismatchFacts {
                    requested_workspace,
                    observed_pane_id: pane_id.as_str().to_string(),
                    observed_pane_workspace: pane_workspace,
                    endpoint,
                },
            ),
        ));
    }
    Ok(VerifiedAmbientPaneAuthority {
        observed,
        endpoint,
    })
}

fn ambient_tmux_endpoint_refusal(
    workspace: &Path,
    cause: pane_refusal::AmbientTmuxEndpointUnavailableCause,
) -> pane_refusal::PaneAuthorityRefusal {
    pane_refusal::PaneAuthorityRefusal::new(
        pane_refusal::PaneAuthorityRefusalFacts::AmbientTmuxEndpointUnavailable(
            pane_refusal::AmbientTmuxEndpointUnavailableFacts {
                requested_workspace: resolve_workspace_for_hash(workspace),
                endpoint: pane_refusal::UnavailablePaneAuthorityFact::new(cause),
            },
        ),
    )
}

#[cfg(target_os = "macos")]
fn caller_controlling_tty() -> Result<u64, pane_refusal::CallerControllingTtyUnavailableCause> {
    // `/dev/tty` proves that this process has a controlling terminal, but its
    // own path and rdev remain the generic alias. Query the process table for
    // the actual controlling device identity.
    let _controlling_tty = std::fs::File::open("/dev/tty")
        .map_err(|_| pane_refusal::CallerControllingTtyUnavailableCause::NoControllingTty)?;
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::zeroed();
    let info_size = std::mem::size_of::<libc::proc_bsdinfo>();
    let read = unsafe {
        libc::proc_pidinfo(
            libc::getpid(),
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            info_size as libc::c_int,
        )
    };
    if read != info_size as libc::c_int {
        return Err(pane_refusal::CallerControllingTtyUnavailableCause::DeviceIdentityUnresolvable);
    }
    Ok(u64::from(unsafe { info.assume_init() }.e_tdev))
}

#[cfg(target_os = "linux")]
fn caller_controlling_tty() -> Result<u64, pane_refusal::CallerControllingTtyUnavailableCause> {
    let controlling_tty = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOCTTY | libc::O_CLOEXEC)
        .open("/dev/tty")
        .map_err(|_| pane_refusal::CallerControllingTtyUnavailableCause::NoControllingTty)?;
    let mut device = 0 as libc::c_uint;
    let result = unsafe { libc::ioctl(controlling_tty.as_raw_fd(), libc::TIOCGDEV, &mut device) };
    if result != 0 {
        return Err(pane_refusal::CallerControllingTtyUnavailableCause::DeviceIdentityUnresolvable);
    }
    Ok(u64::from(device))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn caller_controlling_tty() -> Result<u64, pane_refusal::CallerControllingTtyUnavailableCause> {
    Err(pane_refusal::CallerControllingTtyUnavailableCause::PlatformUnsupported)
}

#[cfg(unix)]
fn pane_tty_device(path: &str) -> Result<u64, pane_refusal::ObservedPaneTtyUnavailableCause> {
    let pane_tty = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOCTTY | libc::O_CLOEXEC)
        .open(path)
        .map_err(|_| pane_refusal::ObservedPaneTtyUnavailableCause::PaneTtyUnresolvable)?;
    let metadata = pane_tty
        .metadata()
        .map_err(|_| pane_refusal::ObservedPaneTtyUnavailableCause::PaneTtyUnresolvable)?;
    if !metadata.file_type().is_char_device() {
        return Err(pane_refusal::ObservedPaneTtyUnavailableCause::PaneTtyNotCharacterDevice);
    }
    Ok(metadata.rdev())
}

#[cfg(not(unix))]
fn pane_tty_device(_path: &str) -> Result<u64, pane_refusal::ObservedPaneTtyUnavailableCause> {
    Err(pane_refusal::ObservedPaneTtyUnavailableCause::PaneTtyUnresolvable)
}

/// B5: the deterministic leader-session naming prefix IS the ownership truth source —
/// shutdown's socket teardown spares sessions carrying it (no separate registry).
pub const LEADER_SESSION_PREFIX: &str = "team-agent-leader-";

/// `leader_session_name`(card §48;`__init__.py:186`)。确定派生 tmux session 名
/// `team-agent-leader-<provider>-<folder>-<sha1[:8]>`(workspace.resolve() 的 sha1 前 8 hex)。
pub fn leader_session_name(provider: Provider, workspace: &Path) -> SessionName {
    let resolved = resolve_workspace_for_hash(workspace);
    let folder_raw = resolved
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("workspace");
    let folder = sanitize_session_folder(folder_raw);
    let hash = sha1_hex_prefix(resolved.to_string_lossy().as_bytes(), 8);
    SessionName::new(format!(
        "{LEADER_SESSION_PREFIX}{}-{folder}-{hash}",
        provider_wire(provider)
    ))
}

/// 0.4.10+ mirror-session fix v2: managed-mode session name with a
/// per-launch nonce.
///
/// Format: `team-agent-leader-<provider>-<folder>-<hash>-<nonce>`.
/// `nonce` = `<pid_hex>-<epoch_nanos_hex>`. The pid distinguishes
/// concurrent launches; the epoch_nanos distinguishes sequential ones.
///
/// Each `team-agent <provider>` entry in the managed (non-tmux) path gets
/// its OWN session, matching the user expectation that
/// `tmux new-session + claude` is independent every time. The workspace-keyed prefix is
/// preserved so existing leader-session-anchored protections
/// (`LEADER_SESSION_PREFIX` matchers in shutdown/cli/mod.rs) still
/// classify these sessions as leader sessions.
///
/// External / attach paths keep the stable `leader_session_name` —
/// per-launch nonce would break `--attach-session <name>` reattach
/// semantics.
fn managed_leader_session_name(provider: Provider, workspace: &Path) -> SessionName {
    let resolved = resolve_workspace_for_hash(workspace);
    let folder_raw = resolved
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("workspace");
    let folder = sanitize_session_folder(folder_raw);
    let hash = sha1_hex_prefix(resolved.to_string_lossy().as_bytes(), 8);
    SessionName::new(format!(
        "{LEADER_SESSION_PREFIX}{}-{folder}-{hash}-{}",
        provider_wire(provider), crate::provider::adapter::next_session_token()
    ))
}

fn managed_leader_session_for_launch(provider: Provider, workspace: &Path) -> SessionName {
    // A fresh inception must not adopt a sibling leader, even when provider
    // and workspace match. Explicit attach/reuse is a separate operation.
    managed_leader_session_name(provider, workspace)
}

/// Base window is `provider_wire` (`claude_code`). A second live leader in
/// the same session cannot reuse that name: tmux then fails
/// `attach-session -t SESSION:claude_code` with `can't find window`.
fn managed_leader_window_from_occupied(
    base: &str,
    occupied: impl IntoIterator<Item = String>,
    nonce: &str,
) -> WindowName {
    let occupied = occupied
        .into_iter()
        .collect::<std::collections::BTreeSet<_>>();
    if !occupied.contains(base) {
        return WindowName::new(base);
    }
    let mut candidate = format!("{base}-{nonce}");
    let mut n = 2u32;
    while occupied.contains(&candidate) {
        candidate = format!("{base}-{nonce}-{n}");
        n = n.saturating_add(1);
        if n > 32 {
            break;
        }
    }
    WindowName::new(candidate)
}

fn managed_leader_window_for_launch(
    provider: Provider,
    workspace: &Path,
    session: &SessionName,
) -> WindowName {
    let base = provider_wire(provider);
    let transport = crate::transport_factory::tmux_workspace_transport(workspace);
    let session_exists = transport.has_session(session).unwrap_or(false);
    if !session_exists {
        return WindowName::new(base);
    }
    let occupied = match transport.list_windows(session) {
        Ok(windows) => windows
            .into_iter()
            .map(|window| window.as_str().to_string())
            .collect::<Vec<_>>(),
        // Cannot prove the base name is free: suffix rather than collide.
        Err(_) => vec![base.to_string()],
    };
    let pid = std::process::id();
    let epoch_nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let nonce = format!("{pid:x}-{epoch_nanos:x}");
    managed_leader_window_from_occupied(base, occupied, &nonce)
}

#[expect(clippy::result_large_err, reason = "LeaderError exposes PromptError by value")]
fn start_argv(
    mode: LeaderStartMode,
    provider_argv: &[String],
    workspace: &Path,
    session_name: Option<&SessionName>,
    leader_window: Option<&WindowName>,
    managed_client_attach_mode: Option<ManagedClientAttachMode>,
) -> Result<Vec<String>, LeaderError> {
    match mode {
        LeaderStartMode::ExecProvider => Ok(provider_argv.to_vec()),
        LeaderStartMode::ManagedTmuxClient | LeaderStartMode::NewTmuxSession => {
            let Some(session) = session_name else {
                return Err(LeaderError::Start(
                    "managed leader session missing".to_string(),
                ));
            };
            let Some(window) = leader_window else {
                return Err(LeaderError::Start(
                    "managed leader window missing".to_string(),
                ));
            };
            let attach_mode = if mode == LeaderStartMode::NewTmuxSession {
                ManagedClientAttachMode::AttachSession
            } else {
                managed_client_attach_mode.ok_or_else(|| {
                    LeaderError::Start("managed client attach mode missing".to_string())
                })?
            };
            managed_client_argv(workspace, session, window, attach_mode)
        }
        LeaderStartMode::AttachExisting => {
            let Some(session) = session_name else {
                return Err(LeaderError::Start("attach session missing".to_string()));
            };
            let argv = vec![
                "tmux".to_string(),
                "attach-session".to_string(),
                "-t".to_string(),
                session.as_str().to_string(),
            ];
            Ok(TmuxBackend::argv_for_workspace(workspace, &argv))
        }
    }
}

fn provider_command_argv(provider: Provider, provider_args: &[String]) -> Vec<String> {
    let mut argv = vec![provider_command_name(provider).to_string()];
    argv.extend(normalized_provider_args(provider_args));
    argv
}

fn normalized_provider_args(provider_args: &[String]) -> impl Iterator<Item = String> + '_ {
    provider_args
        .iter()
        .skip(usize::from(
            provider_args.first().is_some_and(|arg| arg == "--"),
        ))
        .cloned()
}

// 0.3.28 Step 2: `managed_team_session_name` deleted. Both paths use the
// dedicated leader-session namespace; managed launches select a live prefix
// candidate before falling back to the nonce helper, while external/attach
// launches use the stable `leader_session_name`.

#[expect(clippy::result_large_err, reason = "LeaderError exposes PromptError by value")]
fn managed_client_argv(
    workspace: &Path,
    session: &SessionName,
    window: &WindowName,
    attach_mode: ManagedClientAttachMode,
) -> Result<Vec<String>, LeaderError> {
    // Attach to the launch's actual window (base `provider_wire` or a unique
    // suffix). Targeting only `provider_wire` collides when two live leaders
    // share the A-22 session (`can't find window: claude_code`).
    let target = format!("{}:{}", session.as_str(), window.as_str());
    let argv = match attach_mode {
        ManagedClientAttachMode::PiRpc => return Ok(Vec::new()),
        ManagedClientAttachMode::SwitchClient => vec![
            "tmux".to_string(),
            "switch-client".to_string(),
            "-t".to_string(),
            target,
        ],
        ManagedClientAttachMode::AttachSession => vec![
            "tmux".to_string(),
            "attach-session".to_string(),
            "-t".to_string(),
            target,
        ],
    };
    Ok(TmuxBackend::argv_for_workspace(workspace, &argv))
}

#[expect(clippy::result_large_err, reason = "LeaderError exposes PromptError by value")]
fn execute_managed_leader_plan(
    plan: &LeaderStartPlan,
    workspace: &Path,
) -> Result<LeaderLaunchOutcome, LeaderError> {
    execute_managed_leader_plan_attempt(plan, workspace, true, None)
}

#[expect(clippy::result_large_err, reason = "LeaderError exposes PromptError by value")]
fn execute_managed_leader_plan_attempt(
    plan: &LeaderStartPlan,
    workspace: &Path,
    allow_attach_recovery: bool,
    reservation: Option<crate::state::persist::RuntimeLock>,
) -> Result<LeaderLaunchOutcome, LeaderError> {
    let Some(session) = plan.session_name.as_ref() else {
        return Err(LeaderError::Start(
            "managed leader session missing".to_string(),
        ));
    };
    let Some(window) = plan.leader_window.as_ref() else {
        return Err(LeaderError::Start(
            "managed leader window missing".to_string(),
        ));
    };
    // 0.5.x Phase 1d Batch 6: use the factory tmux channel helper
    // (thin wrapper over `TmuxBackend::for_workspace`) for
    // grep-visibility of every intentional tmux-only leader-launcher
    // site. Semantics unchanged; managed leader hosting stays
    // tmux-only per design §Batch 6.
    let transport = crate::transport_factory::tmux_workspace_transport(workspace);
    let session_existed_before = transport.has_session(session).map_err(|error| {
        LeaderError::Start(format!("managed leader session probe failed: {error}"))
    })?;
    #[cfg(unix)]
    let pipe = if plan.argv.iter().any(|s| s == "attach-session")
        && (plan.mode != LeaderStartMode::NewTmuxSession || std::io::stdin().is_terminal()) {
        Some(WrapperPipe::new(workspace)?)
    } else { None };
    #[cfg(not(unix))]
    let pipe: Option<WrapperPipe> = None;
    let carrier = plan.leader_prompt.as_ref().and_then(|p| p.agy.as_ref());
    #[cfg(unix)]
    let supervised = carrier
        .map(|c| c.supervised(&plan.provider_argv))
        .transpose()?;
    #[cfg(not(unix))]
    let supervised: Option<Vec<String>> = None;
    let provider_argv = supervised.as_deref().unwrap_or(&plan.provider_argv);
    let spawned = if let Some(pipe) = pipe.as_ref() {
        transport
            .spawn_managed_leader(
                session,
                window,
                provider_argv,
                workspace,
                &plan.leader_env,
                &leader_env_unset_for_provider(plan.provider),
                provider_command_name(plan.provider),
                !session_existed_before,
                Some(&pipe.path),
            )
            .map_err(|error| prompt_aware_spawn_error(plan, error))?
    } else {
        ensure_managed_leader_pane(
            &transport,
            session,
            window,
            plan,
            provider_argv,
            workspace,
            session_existed_before,
        )?
    };
    // A-55 (window rename race): tmux defaults `allow-rename` + `automatic-rename`
    // ON, so the pane's shell wrapper can print an OSC title-set escape during
    // init (zshrc/starship/PROMPT_COMMAND) and rename the window away from WINDOW
    // between spawn-poll and attach — making `attach-session -t SESSION:WINDOW`
    // fail with "can't find window: WINDOW". Lock both off right after spawn,
    // before run_leader_argv. Best-effort: a failure must NOT abort the launcher
    // (old tmux may lack the option), but it is audited below.
    let (rename_result, rename_stderr) =
        lock_down_window_rename(&transport, session, &spawned.window);
    write_window_rename_lockdown_event(workspace, &rename_result, &rename_stderr);
    let publication = match persist_managed_leader_binding(plan, workspace, &spawned) {
        Ok(publication) => publication,
        Err(error) => {
            cleanup_managed_leader_resources(
                &transport,
                session,
                &spawned,
                session_existed_before,
                workspace,
                "binding_persist_failed",
            );
            return Err(error);
        }
    };
    drop(reservation);
    spawn_managed_provider_startup_prompt_handler(
        plan.provider,
        workspace.to_path_buf(),
        spawned.pane_id.as_str().to_string(),
    );
    if plan.mode == LeaderStartMode::NewTmuxSession && !std::io::stdin().is_terminal() {
        if let Some(carrier) = carrier {
            carrier.hand_off();
        }
        return Ok(LeaderLaunchOutcome {
            status: LeaderLaunchStatus::Detached,
            exit_code: Some(0),
            session_name: plan.session_name.clone(),
            reason: None,
        });
    }
    let process = match run_leader_argv(
        &plan.argv,
        &BTreeMap::new(),
        plan,
        workspace,
        Some((ManagedAttachWatch {
            transport: &transport,
            spawned: &spawned,
            session,
            session_existed_before,
            workspace,
            provider_label: provider_command_name(plan.provider),
        }, pipe)),
    ) {
        Ok(process) => process,
        Err(error) => {
            cleanup_managed_leader_resources(
                &transport,
                session,
                &spawned,
                session_existed_before,
                workspace,
                "launcher_spawn_failed",
            );
            if let Some(publication) = &publication { publication.restore()?; }
            return Err(error);
        }
    };
    if process.intentional_teardown {
        if let Some(publication) = &publication { publication.restore()?; }
        return Ok(LeaderLaunchOutcome {
            status: LeaderLaunchStatus::Exited,
            exit_code: Some(0),
            session_name: plan.session_name.clone(),
            reason: None,
        });
    }
    let code = process.status.code();
    if !process.status.success() {
        cleanup_managed_leader_resources(
            &transport,
            session,
            &spawned,
            session_existed_before,
            workspace,
            "launcher_exit_failed",
        );
        // Roll this attempt back before the retry captures its own registry preimage.
        if let Some(publication) = &publication { publication.restore()?; }
        let failure = LeaderError::Start(leader_launcher_failure(&process));
        if let Some(carrier) = carrier {
            carrier.cleanup();
        }
        if allow_attach_recovery {
            if let Ok(retry_plan) = managed_leader_attach_recovery_plan(plan, workspace) {
                return execute_managed_leader_plan_attempt(&retry_plan, workspace, false, None);
            }
        }
        return Err(failure);
    }
    if let Err(error) = ensure_managed_provider_live_after_attach(&transport, &spawned) {
        cleanup_managed_leader_resources(
            &transport,
            session,
            &spawned,
            session_existed_before,
            workspace,
            "provider_not_live_after_attach",
        );
        if let Some(publication) = &publication { publication.restore()?; }
        return Err(error);
    }
    if let Some(carrier) = carrier {
        carrier.hand_off();
    }
    Ok(LeaderLaunchOutcome {
        status: LeaderLaunchStatus::Exited,
        exit_code: code,
        session_name: plan.session_name.clone(),
        reason: None,
    })
}

#[expect(clippy::result_large_err, reason = "LeaderError exposes PromptError by value")]
fn managed_leader_attach_recovery_plan(
    plan: &LeaderStartPlan,
    workspace: &Path,
) -> Result<LeaderStartPlan, LeaderError> {
    let session = managed_leader_session_for_launch(plan.provider, workspace);
    let window = managed_leader_window_for_launch(plan.provider, workspace, &session);
    let attach_mode = if plan.argv.iter().any(|arg| arg == "switch-client") {
        ManagedClientAttachMode::SwitchClient
    } else {
        ManagedClientAttachMode::AttachSession
    };
    let argv = managed_client_argv(workspace, &session, &window, attach_mode)?;
    let mut retry_plan = plan.clone();
    if plan.provider == Provider::Agy {
        // Reuse this launch's prompt snapshot, not a possibly changed host setting.
        retry_plan.provider_argv.drain(1..7);
        retry_plan.leader_prompt = Some(super::prompt::agy_prompt(
            &mut retry_plan.provider_argv,
            session.as_str(),
            &plan.workspace,
            None,
            plan.leader_prompt.as_ref(),
        )?);
    }
    retry_plan.session_name = Some(session);
    retry_plan.leader_window = Some(window);
    retry_plan.argv = argv;
    Ok(retry_plan)
}

#[expect(clippy::result_large_err, reason = "LeaderError exposes PromptError by value")]
fn ensure_managed_leader_pane(
    transport: &dyn Transport,
    session: &SessionName,
    window: &WindowName,
    plan: &LeaderStartPlan,
    provider_argv: &[String],
    workspace: &Path,
    session_existed_before: bool,
) -> Result<SpawnResult, LeaderError> {
    let unset = leader_env_unset_for_provider(plan.provider);
    let label = provider_command_name(plan.provider);
    if session_existed_before {
        transport.spawn_into_with_leader_shell_wrapper(
            session,
            window,
            provider_argv,
            workspace,
            &plan.leader_env,
            &unset,
            label,
        )
    } else {
        transport.spawn_first_with_leader_shell_wrapper(
            session,
            window,
            provider_argv,
            workspace,
            &plan.leader_env,
            &unset,
            label,
        )
    }
    .map_err(|error| prompt_aware_spawn_error(plan, error))
}

fn prompt_aware_spawn_error(plan: &LeaderStartPlan, error: TransportError) -> LeaderError {
    let Some(metadata) = plan.leader_prompt.as_ref() else {
        return LeaderError::Start(error.to_string());
    };
    // Transport subprocess errors contain the full tmux shell argv. Preserve
    // real exit/I/O evidence without exposing the process-level prompt payload.
    let mut safe = super::prompt::PromptError::new(
        "leader_prompt_carrier_failed",
        "Leader prompt-bearing transport spawn failed; argv and stderr withheld",
        Some(&metadata.config_path),
    )
    .for_provider(plan.provider);
    match error {
        TransportError::Subprocess { code, .. } => safe.exit_code = code,
        TransportError::Spawn { source, .. } | TransportError::Inject { source, .. }
            | TransportError::Capture { source } | TransportError::Io(source) => {
            safe.io_kind = Some(format!("{:?}", source.kind()));
        }
        oversized @ TransportError::CommandTooLong { .. } => {
            safe.error = oversized.to_string();
        }
        _ => {}
    }
    safe.action = "Inspect the owned launcher and transport metadata; do not repeat or change carriers to bypass the failure";
    LeaderError::Prompt(safe)
}

struct ManagedAttachWatch<'a> {
    transport: &'a dyn Transport,
    spawned: &'a SpawnResult,
    session: &'a SessionName,
    session_existed_before: bool,
    workspace: &'a Path,
    provider_label: &'a str,
}



fn managed_attach_should_teardown(watch: &ManagedAttachWatch<'_>) -> bool {
    matches!(
        leader_provider_health(
            watch.transport,
            &watch.spawned.pane_id,
            watch.provider_label
        ),
        LeaderProviderHealth::ProviderExited | LeaderProviderHealth::Unreachable
    )
}

fn apply_clear_to_leader_receiver(
    recv: &mut serde_json::Map<String, serde_json::Value>,
    pane_id: &str,
) -> bool {
    let mut changed = false;
    if let Some(arr) = recv
        .get_mut("bound_panes")
        .and_then(serde_json::Value::as_array_mut)
    {
        let before = arr.len();
        arr.retain(|pane| pane.get("pane_id").and_then(serde_json::Value::as_str) != Some(pane_id));
        if arr.len() != before {
            changed = true;
        }
    }
    let scalar_match = recv.get("pane_id").and_then(serde_json::Value::as_str) == Some(pane_id);
    if scalar_match {
        // Historical alternate panes are not authority to rebind a leader.
        recv.insert("status".to_string(), serde_json::json!("exited"));
        recv.remove("pane_id");
        recv.remove("pane");
        crate::lifecycle::carrier::record(recv, None);
        changed = true;
    }
    changed
}

fn clear_managed_leader_receiver_pane(workspace: &Path, pane_id: &str) {
    let Ok(mut state) = crate::state::persist::load_runtime_state_without_migrations(workspace)
    else {
        return;
    };
    let socket = crate::tmux_backend::socket_path_for_workspace(workspace)
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_else(|| crate::tmux_backend::socket_name_for_workspace(workspace));
    let mut changed = false;
    if let Some(teams) = state
        .get_mut("teams")
        .and_then(serde_json::Value::as_object_mut)
    {
        for (_key, team) in teams.iter_mut() {
            let Some(team_obj) = team.as_object_mut() else {
                continue;
            };
            // Pane numbers are server-local, including during rollback.
            let owns_receiver = team_obj.get("leader_receiver").is_some_and(|receiver| {
                receiver.get("pane_id").and_then(serde_json::Value::as_str) == Some(pane_id)
                    && receiver
                        .get("tmux_socket")
                        .and_then(serde_json::Value::as_str)
                        .is_some_and(|endpoint| crate::topology::same_endpoint(endpoint, &socket))
            });
            if !owns_receiver {
                continue;
            }
            if let Some(recv) = team_obj
                .get_mut("leader_receiver")
                .and_then(serde_json::Value::as_object_mut)
            {
                if apply_clear_to_leader_receiver(recv, pane_id) {
                    changed = true;
                }
            }
            // Dedicated launch owners are historical identity, not a delivery
            // endpoint. Detach the receiver but retain the exact owner tuple.
            if team_obj.get("team_key").and_then(serde_json::Value::as_str).is_some_and(|k| k.starts_with("leader-")) {
                continue;
            }
            if let Some(owner) = team_obj
                .get_mut("team_owner")
                .and_then(serde_json::Value::as_object_mut)
            {
                if owner.get("pane_id").and_then(serde_json::Value::as_str) == Some(pane_id) {
                    owner.remove("pane_id");
                    changed = true;
                }
            }
        }
    }
    if !changed {
        return;
    }
    let team_key = state
        .get("active_team_key")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("current")
        .to_string();
    let _ = crate::state::repository::StateRepository::new(workspace).save(
        crate::state::repository::StateWriteIntent::LeaderStartBinding {
            team_key: &team_key,
        },
        &state,
    );
}

fn cleanup_managed_leader_resources(
    transport: &dyn Transport,
    session: &SessionName,
    spawned: &SpawnResult,
    session_existed_before: bool,
    workspace: &Path,
    reason: &str,
) {
    // Own window only — never kill-server (same socket may host other teams).
    // Last window in the session lets tmux destroy the session itself.
    let window_target = Target::SessionWindow {
        session: spawned.session.clone(),
        window: spawned.window.clone(),
    };
    let window_result = transport
        .kill_window(&window_target)
        .map(|_| "ok".to_string())
        .unwrap_or_else(|error| error.to_string());
    let mut action = "kill_window".to_string();
    let mut result = window_result;
    if !session_existed_before {
        match transport.list_windows(session) {
            Ok(windows) if windows.is_empty() => {
                let session_result = transport
                    .kill_session(session)
                    .map(|_| "ok".to_string())
                    .unwrap_or_else(|error| error.to_string());
                action = "kill_window+kill_session".to_string();
                result = format!("{result};kill_session={session_result}");
            }
            Ok(_) => {}
            Err(error) => {
                action = "kill_window+list_windows_err".to_string();
                result = format!("{result};list_windows={error}");
            }
        }
    }
    clear_managed_leader_receiver_pane(workspace, spawned.pane_id.as_str());
    write_leader_startup_prompt_event(
        workspace,
        "leader.launcher.rollback",
        serde_json::json!({
            "reason": reason,
            "session": session.as_str(),
            "pane_id": spawned.pane_id.as_str(),
            "session_preexisted": session_existed_before,
            "action": action,
            "result": result,
        }),
    );
}

/// 0.4.x (CR C-1): leader provider env-unset list — SINGLE SOURCE OF TRUTH
/// reused from worker spawn (`profile_launch::provider_env_unsets`).
/// Audit grep guard: this function MUST be the only place in
/// `crates/team-agent/src/leader/` that constructs a Claude/Codex/Copilot
/// env-unset list. Any new code path that needs it must call this function
/// or the underlying `provider_env_unsets`. Use `AuthMode::Subscription` —
/// the leader is the user's interactive provider, never CompatibleApi/
/// OfficialApi which are worker-only auth modes today.
fn leader_env_unset_for_provider(provider: Provider) -> Vec<String> {
    crate::lifecycle::profile_launch::provider_env_unsets(
        provider,
        crate::model::enums::AuthMode::Subscription,
    ).into_iter().collect()
}

#[expect(clippy::result_large_err, reason = "LeaderError exposes PromptError by value")]
fn ensure_managed_provider_live_after_attach(
    transport: &dyn Transport,
    spawned: &SpawnResult,
) -> Result<(), LeaderError> {
    let live = match transport.liveness(&spawned.pane_id) {
        Ok(PaneLiveness::Live) => true,
        Ok(PaneLiveness::Dead) => false,
        Ok(PaneLiveness::Unknown) | Err(_) => managed_spawned_pane_in_targets(transport, spawned),
    };
    if live {
        return Ok(());
    }
    Err(LeaderError::Start(format!(
        "managed leader provider pane is not running after tmux client returned: {} {}:{}",
        spawned.pane_id.as_str(),
        spawned.session.as_str(),
        spawned.window.as_str()
    )))
}

/// Reconcile real pane liveness with the supervising wrapper's exit receipt.
/// Restored provider output may contain any exit-marker text; it is not process
/// state and must never authorize destructive managed-window cleanup.
pub fn leader_provider_health(
    transport: &dyn Transport,
    pane_id: &PaneId,
    _expected_provider_label: &str,
) -> LeaderProviderHealth {
    if matches!(transport.liveness(pane_id), Ok(PaneLiveness::Dead)) {
        return LeaderProviderHealth::Unreachable;
    }
    if matches!(transport.provider_exit_status(pane_id), Ok(Some(_))) {
        return LeaderProviderHealth::ProviderExited;
    }
    // Missing/unsupported receipts (including old wrappers) are not proof of exit.
    LeaderProviderHealth::Alive
}

/// Health status reported by [`leader_provider_health`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeaderProviderHealth {
    /// Provider process appears to be the pane's current command.
    Alive,
    /// Pane has fallen back to a shell with the exit marker present —
    /// provider has exited.
    ProviderExited,
    /// Pane is dead / unaddressable.
    Unreachable,
}


fn managed_spawned_pane_in_targets(transport: &dyn Transport, spawned: &SpawnResult) -> bool {
    transport
        .list_targets()
        .unwrap_or_default()
        .iter()
        .any(|pane| {
            pane.pane_id.as_str() == spawned.pane_id.as_str()
                && pane.session.as_str() == spawned.session.as_str()
                && pane.window_name.as_ref().map(WindowName::as_str)
                    == Some(spawned.window.as_str())
        })
}

/// Keep the launcher's native identity with the canonical pane. The backing
/// JSONL may not exist until Pi's first turn; receipt observation resolves it by
/// exact header, never by filename/mtime or the Team Agent owner UUID.
fn bind_plan_session(receiver: &mut serde_json::Value, plan: &LeaderStartPlan) {
    if let Some(capture) = &plan.session_capture {
        let native = serde_json::json!({
            "expected_session_id": capture.expected_session_id,
            "provider_projects_root": capture.provider_projects_root,
            "spawn_cwd": capture.spawn_cwd,
            "spawned_at": capture.spawned_at,
            "pane_id": receiver.get("pane_id"),
            "tmux_socket": receiver.get("tmux_socket"),
            "leader_session_uuid": receiver.get("leader_session_uuid"),
            "owner_epoch": receiver.get("owner_epoch"),
        });
        receiver["native_session"] = native;
    }
}

#[expect(clippy::result_large_err, reason = "LeaderError exposes PromptError by value")]
fn persist_managed_leader_binding(
    plan: &LeaderStartPlan,
    workspace: &Path,
    spawned: &SpawnResult,
) -> Result<Option<super::lease::InceptionRegistryPublication>, LeaderError> {
    persist_managed_leader_binding_with_metadata(plan, workspace, spawned, serde_json::json!({}))
}

#[expect(
    clippy::result_large_err,
    reason = "LeaderError exposes PromptError by value"
)]
fn persist_managed_leader_binding_with_metadata(
    plan: &LeaderStartPlan,
    workspace: &Path,
    spawned: &SpawnResult,
    mut metadata: serde_json::Value,
) -> Result<Option<super::lease::InceptionRegistryPublication>, LeaderError> {
    let identity = plan
        .identity
        .as_ref()
        .ok_or_else(|| LeaderError::Start("managed leader identity missing".to_string()))?;
    let socket = crate::tmux_backend::socket_path_for_workspace(workspace)
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_else(|| crate::tmux_backend::socket_name_for_workspace(workspace));
    // This is the launcher's owned spawn receipt, not an inferred pane number.
    let observed = PaneInfo {
        pane_id: spawned.pane_id.clone(),
        session: spawned.session.clone(),
        window_name: Some(spawned.window.clone()),
        pane_pid: spawned.child_pid,
        window_index: None,
        pane_index: None,
        tty: None,
        current_command: None,
        current_path: Some(workspace.to_path_buf()),
        active: true,
        leader_env: plan.leader_env.clone(),
    };
    bind_plan_session(&mut metadata, plan);
    super::lease::incept_launched_leader(
        workspace,
        identity,
        plan.provider,
        &observed,
        &socket,
        &metadata,
        plan.is_external_leader,
        plan.mode,
    )
}

#[expect(clippy::result_large_err, reason = "LeaderError exposes PromptError by value")]
fn persist_exec_provider_leader_binding(
    plan: &LeaderStartPlan,
    workspace: &Path,
    authority: &VerifiedAmbientPaneAuthority,
    is_external_leader: bool,
) -> Result<(), LeaderError> {
    let identity = plan
        .identity
        .as_ref()
        .ok_or_else(|| LeaderError::Start("exec provider leader identity missing".to_string()))?;
    let mut metadata = serde_json::json!({});
    bind_plan_session(&mut metadata, plan);
    if plan.provider == Provider::Pi && metadata["native_session"].is_object() {
        let pid = std::process::id();
        metadata["native_session"]["pi_supervisor"] = serde_json::json!({
            "pid": pid, "birth": crate::lifecycle::carrier::birth_identity(pid),
        });
    }
    super::lease::incept_launched_leader(
        workspace,
        identity,
        plan.provider,
        &authority.observed,
        &authority.endpoint,
        &metadata,
        is_external_leader,
        plan.mode,
    ).map(|_| ())
}

enum CurrentTmuxPaneInfoError {
    QueryFailed,
    PaneNotFound,
}

fn current_tmux_pane_info(
    pane_id: &PaneId,
    endpoint: &str,
) -> Result<crate::transport::PaneInfo, CurrentTmuxPaneInfoError> {
    crate::transport_factory::tmux_endpoint_transport(endpoint)
        .list_targets()
        .map_err(|_| CurrentTmuxPaneInfoError::QueryFailed)?
        .into_iter()
        .find(|target| target.pane_id == *pane_id)
        .ok_or(CurrentTmuxPaneInfoError::PaneNotFound)
}

#[expect(clippy::result_large_err, reason = "LeaderError exposes PromptError by value")]
fn run_leader_argv(
    argv: &[String],
    env: &BTreeMap<String, String>,
    plan: &LeaderStartPlan,
    workspace: &Path,
    mut managed_watch: Option<(ManagedAttachWatch<'_>, Option<WrapperPipe>)>,
) -> Result<LeaderProcessExit, LeaderError> {
    let Some(program) = argv.first() else {
        return Err(LeaderError::Start(
            "leader launch argv is empty".to_string(),
        ));
    };
    let diagnostics_path = launcher_diagnostics_path(workspace);
    if let Err(error) = write_launcher_diagnostics_header(&diagnostics_path, plan, argv) {
        return Err(LeaderError::Start(format!(
            "leader launcher diagnostics unavailable; startup_stage=diagnostics_create; launcher_diagnostics={}; error={error}",
            diagnostics_path.display()
        )));
    }
    // 0.4.x regression fix (env-leak scenario 1, in-tmux ExecProvider path):
    // the managed-tmux path got the provider env-unset block via the shell
    // wrapper (cb9c217), but the ExecProvider in-tmux path here is a direct
    // Command::spawn().wait() — it inherits the parent process's full env
    // including any CLAUDE_CODE_SESSION_ID / CLAUDE_CODE_CHILD_SESSION /
    // CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS / CLAUDE_CODE_ENTRYPOINT /
    // CLAUDE_CODE_EXECPATH / CLAUDECODE that the launching shell carries.
    // Apply the SAME env-unset list used by the managed path (CR R6 single
    // source: profile_launch::provider_env_unsets via
    // leader_env_unset_for_provider).
    let env_unset = leader_env_unset_for_provider(plan.provider);
    let mut command = Command::new(program);
    command.args(argv.iter().skip(1)).stdin(Stdio::inherit());
    let capture_stdout = !std::io::stdout().is_terminal();
    command.stdout(if capture_stdout {
        Stdio::piped()
    } else {
        Stdio::inherit()
    });
    let capture_stderr =
        plan.mode != LeaderStartMode::ExecProvider || !std::io::stderr().is_terminal();
    command.stderr(if capture_stderr {
        Stdio::piped()
    } else {
        Stdio::inherit()
    });
    // 0.4.x order fix: env_remove MUST run AFTER envs(). The `env` map comes
    // from `merged_exec_env` which seeds with `std::env::vars().collect()` —
    // calling `.envs(env)` re-adds every inherited CLAUDE_CODE_* the launching
    // shell carried, overwriting any prior env_remove. By removing AFTER the
    // bulk envs() call, the final Command env table has the leak keys
    // structurally absent. Verified by the regression grep guard that the
    // env_remove call appears AFTER `command.envs(env)`.
    command.envs(env);
    crate::layout::worker_env::scrub_command(&mut command);
    for key in &env_unset {
        command.env_remove(key);
    }
    if matches!(
        plan.mode,
        LeaderStartMode::ManagedTmuxClient | LeaderStartMode::NewTmuxSession
    ) && argv.iter().any(|arg| arg == "attach-session")
    {
        command.env_remove("TMUX");
        command.env_remove("TMUX_PANE");
    }
    #[cfg(unix)]
    let signals = if let Some((watch, Some(pipe))) = managed_watch.as_mut() {
        if let Some(pid) = watch.spawned.child_pid { pipe.watch_pane(pid)?; }
        Some(Signals::install()?)
    } else { None };
    let mut child = command.spawn().map_err(|error| {
        LeaderError::Start(format!(
            "leader launcher spawn failed; startup_stage=spawn; launcher_diagnostics={}; error={error}",
            diagnostics_path.display()
        ))
    })?;
    append_launcher_diagnostics(&diagnostics_path, "startup_stage=spawned\n").map_err(|error| {
        LeaderError::Start(format!(
            "leader launcher diagnostics write failed; startup_stage=spawned; launcher_diagnostics={}; error={error}",
            diagnostics_path.display()
        ))
    })?;
    // Captured transport diagnostics can echo the shell argv carrying the
    // prompt. Do not tee those bytes before redaction. Native ExecProvider
    // business streams and inherited TTY stdout keep their existing behavior.
    let withhold_transport_output =
        plan.leader_prompt.is_some() && plan.mode != LeaderStartMode::ExecProvider;
    let stdout_reader = child.stdout.take().map(|mut child_stdout| {
        std::thread::spawn(move || {
            let mut captured = Vec::new();
            let mut buf = [0_u8; 4096];
            while let Ok(read) = child_stdout.read(&mut buf) {
                if read == 0 {
                    break;
                }
                if !withhold_transport_output {
                    let _ = std::io::stdout().write_all(&buf[..read]);
                }
                captured.extend_from_slice(&buf[..read]);
            }
            captured
        })
    });
    let stderr_reader = child.stderr.take().map(|mut child_stderr| {
        std::thread::spawn(move || {
            let mut captured = Vec::new();
            let mut buf = [0_u8; 4096];
            while let Ok(read) = child_stderr.read(&mut buf) {
                if read == 0 {
                    break;
                }
                if !withhold_transport_output {
                    let _ = std::io::stderr().write_all(&buf[..read]);
                }
                captured.extend_from_slice(&buf[..read]);
            }
            captured
        })
    });
    if plan.mode == LeaderStartMode::ExecProvider {
        spawn_exec_provider_startup_prompt_handler(plan.provider, workspace.to_path_buf());
    }
    #[cfg(unix)]
    let (status, intentional_teardown) = if let (Some((watch, Some(mut pipe))), Some(signals)) = (managed_watch, signals) {
        wait_managed_attach_child(&mut child, &watch, &mut pipe, &signals)?
    } else { (child.wait()?, false) };
    #[cfg(not(unix))]
    let (status, intentional_teardown) = (child.wait()?, false);
    let stdout = match stdout_reader {
        Some(reader) => match reader.join() {
            Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(_) => String::new(),
        },
        None => String::new(),
    };
    let stderr = match stderr_reader {
        Some(reader) => match reader.join() {
            Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(_) => String::new(),
        },
        None => String::new(),
    };
    append_launcher_diagnostics(
        &diagnostics_path,
        &format!(
            "startup_stage=exited\nexit_code={}\nchild_stdout={}\nchild_stderr={}\n",
            status
                .code()
                .map(|code| code.to_string())
                .unwrap_or_else(|| "signal".to_string()),
            prompt_aware_diagnostic_text(plan, &stdout),
            prompt_aware_diagnostic_text(plan, &stderr),
        ),
    )
    .map_err(|error| {
        LeaderError::Start(format!(
            "leader launcher diagnostics write failed; startup_stage=exited; launcher_diagnostics={}; error={error}",
            diagnostics_path.display()
        ))
    })?;
    let stderr = if plan.leader_prompt.is_some() {
        prompt_aware_diagnostic_text(plan, &stderr)
    } else {
        stderr
    };
    Ok(LeaderProcessExit {
        status,
        stderr,
        diagnostics_path,
        intentional_teardown,
    })
}

#[cfg(unix)]
#[expect(clippy::result_large_err, reason = "LeaderError exposes PromptError by value")]
fn wait_managed_attach_child(
    child: &mut std::process::Child, watch: &ManagedAttachWatch<'_>, pipe: &mut WrapperPipe, signals: &Signals,
) -> Result<(std::process::ExitStatus, bool), LeaderError> {
    let mut exited = managed_attach_should_teardown(watch);
    loop {
        if let Some(status) = child.try_wait()? {
            // A client that detached normally leaves a live provider alone. An
            // attach failure must propagate even if the pane exited concurrently.
            if !status.success() || (!exited && !signals.terminated() && !managed_attach_should_teardown(watch)) {
                return Ok((status, false));
            }
            exited = true;
        }
        if exited || signals.terminated() {
            let reason = if signals.terminated() { "launcher_signal" } else { "provider_exited" };
            cleanup_managed_leader_resources(watch.transport, watch.session, watch.spawned,
                watch.session_existed_before, watch.workspace, reason);
            return Ok((terminate_managed_attach_child(child)?, true));
        }
        exited = signals.wait(pipe)?;
    }
}

#[expect(clippy::result_large_err, reason = "LeaderError exposes PromptError by value")]
fn terminate_managed_attach_child(
    child: &mut std::process::Child,
) -> Result<std::process::ExitStatus, LeaderError> {
    if let Some(status) = child.try_wait().map_err(LeaderError::Io)? {
        return Ok(status);
    }
    #[cfg(unix)]
    unsafe {
        libc::kill(child.id() as i32, libc::SIGTERM);
    }
    for _ in 0..20 {
        std::thread::sleep(Duration::from_millis(50));
        if let Some(status) = child.try_wait().map_err(LeaderError::Io)? {
            return Ok(status);
        }
    }
    let _ = child.kill();
    child.wait().map_err(LeaderError::Io)
}

fn launcher_diagnostics_path(workspace: &Path) -> PathBuf {
    let stamp = chrono::Utc::now().format("%Y%m%d-%H%M%S%.6f");
    workspace.join(".team").join("logs").join(format!(
        "launcher-diagnostics-{stamp}-{}.log",
        std::process::id()
    ))
}

fn prompt_aware_diagnostic_text(plan: &LeaderStartPlan, text: &str) -> String {
    if plan.leader_prompt.is_some() {
        "[withheld: Leader prompt-bearing launch]".to_string()
    } else {
        crate::redaction::redact_external_text(text)
    }
}

fn write_launcher_diagnostics_header(
    path: &Path,
    plan: &LeaderStartPlan,
    argv: &[String],
) -> Result<(), std::io::Error> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let metadata = plan
        .leader_prompt
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?
        .map(|metadata| format!("leader_prompt={metadata}\n"))
        .unwrap_or_default();
    std::fs::write(
        path,
        format!(
            "startup_stage=prepare\nmode={:?}\nprovider={}\nargv={}\n{}",
            plan.mode,
            provider_wire(plan.provider),
            prompt_aware_diagnostic_text(plan, &argv.join(" ")),
            metadata,
        ),
    )
}

fn append_launcher_diagnostics(path: &Path, text: &str) -> Result<(), std::io::Error> {
    use std::io::Write as _;
    let mut file = std::fs::OpenOptions::new().append(true).open(path)?;
    file.write_all(text.as_bytes())
}

const LEADER_STDERR_LIMIT: usize = 8192;

struct LeaderProcessExit {
    status: std::process::ExitStatus,
    stderr: String,
    diagnostics_path: PathBuf,
    intentional_teardown: bool,
}


fn leader_launcher_failure(process: &LeaderProcessExit) -> String {
    let status = process
        .status
        .code()
        .map(|code| code.to_string())
        .unwrap_or_else(|| "signal".to_string());
    format!(
        "{}; startup_stage=exited; launcher_diagnostics={}",
        format_launcher_failure(&status, process.status.code().is_none(), &process.stderr),
        process.diagnostics_path.display()
    )
}

fn format_launcher_failure(status: &str, signaled: bool, raw_stderr: &str) -> String {
    let stderr_class = classify_launcher_stderr(raw_stderr, signaled);
    let stderr = bounded_stderr_text(crate::redaction::redact_external_text(raw_stderr.trim()));
    let stderr = if stderr.is_empty() {
        "<empty>".to_string()
    } else {
        stderr
    };
    format!(
        "leader launcher exited with status {status}; stderr_class={stderr_class}; stderr_excerpt={stderr}"
    )
}

fn bounded_stderr_text(stderr: String) -> String {
    if stderr.len() <= LEADER_STDERR_LIMIT {
        return stderr;
    }
    let mut start = stderr.len() - LEADER_STDERR_LIMIT;
    while !stderr.is_char_boundary(start) {
        start += 1;
    }
    stderr[start..].to_string()
}

fn classify_launcher_stderr(stderr: &str, signaled: bool) -> &'static str {
    let stderr = stderr.to_ascii_lowercase();
    if stderr.contains("server exited") {
        "server_exited"
    } else if stderr.contains("no server running") || stderr.contains("failed to connect to server")
    {
        "no_server"
    } else if stderr.contains("not a terminal") {
        "not_a_terminal"
    } else if stderr.contains("can't find session") || stderr.contains("no sessions") {
        "target_missing"
    } else if signaled {
        "signal"
    } else {
        "non_zero"
    }
}

fn spawn_exec_provider_startup_prompt_handler(provider: Provider, workspace: PathBuf) {
    let Some(pane_id) = std::env::var("TMUX_PANE")
        .ok()
        .filter(|value| !value.trim().is_empty())
    else {
        write_leader_startup_prompt_event(
            &workspace,
            "leader.startup_prompt_skipped",
            serde_json::json!({
                "provider": provider_wire(provider),
                "reason": "tmux_pane_missing",
                "action": "skip",
            }),
        );
        return;
    };
    std::thread::spawn(move || {
        let transport = tmux_transport_for_current_pane();
        let _ = handle_exec_provider_startup_prompts(
            provider, &workspace, &pane_id, &transport, 30, 0.5,
        );
    });
}

fn spawn_managed_provider_startup_prompt_handler(
    provider: Provider,
    workspace: PathBuf,
    pane_id: String,
) {
    std::thread::spawn(move || {
        let transport = crate::transport_factory::tmux_workspace_transport(&workspace);
        let _ = handle_exec_provider_startup_prompts(
            provider, &workspace, &pane_id, &transport, 30, 0.5,
        );
    });
}

fn tmux_transport_for_current_pane() -> TmuxBackend {
    // Phase 1d Batch 6: factory tmux channel helpers for
    // grep-visibility. Semantics unchanged; this is intentionally
    // tmux-only (caller pane = tmux `$TMUX` endpoint or default socket,
    // MUST-12 anchor).
    crate::tmux_backend::socket_name_from_tmux_env()
        .map(|endpoint| crate::transport_factory::tmux_endpoint_transport(&endpoint))
        .unwrap_or_else(crate::transport_factory::tmux_default_transport)
}

fn handle_exec_provider_startup_prompts(
    provider: Provider,
    workspace: &Path,
    pane_id: &str,
    transport: &dyn Transport,
    checks: usize,
    sleep_s: f64,
) -> crate::provider::StartupPromptOutcome {
    let target = Target::Pane(PaneId::new(pane_id.to_string()));
    let outcome = match provider {
        Provider::Claude | Provider::ClaudeCode => crate::provider::claude_handle_startup_prompts_with(
            transport, &target, checks, sleep_s, false,
        ),
        _ => get_adapter(provider).handle_startup_prompts_outcome(transport, &target, checks, sleep_s),
    };
    for handled in &outcome.handled {
        write_leader_startup_prompt_event(
            workspace,
            "leader.startup_prompt_handled",
            serde_json::json!({
                "provider": provider_wire(provider),
                "pane_id": pane_id,
                "prompt": handled.prompt,
                "action": handled.action,
            }),
        );
    }
    if let Some(error) = &outcome.capture_error {
        write_leader_startup_prompt_event(
            workspace,
            "leader.startup_prompt_capture_failed",
            serde_json::json!({
                "provider": provider_wire(provider),
                "pane_id": pane_id,
                "action": "capture",
                "error": error,
            }),
        );
    }
    outcome
}

fn write_leader_startup_prompt_event(workspace: &Path, event: &str, fields: serde_json::Value) {
    let _ = crate::event_log::EventLog::new(workspace).write(event, fields);
}

/// A-55 (window rename race): lock the freshly-spawned leader window against
/// rename — `allow-rename off` (refuse pane-internal OSC title-set renames)
/// AND `automatic-rename off` (refuse tmux's own command-driven rename). Both
/// must be set; tmux treats them as independent. Best-effort: a failure must
/// NOT abort the launcher (old tmux may lack the option) — return the outcome
/// for audit instead of propagating an error. Returns (result, tmux_stderr).
fn lock_down_window_rename(
    transport: &dyn Transport,
    session: &SessionName,
    window: &WindowName,
) -> (String, String) {
    let allow_rename = transport.set_window_option(session, window, "allow-rename", "off");
    let automatic_rename = transport.set_window_option(session, window, "automatic-rename", "off");
    let (result, stderr) = match (&allow_rename, &automatic_rename) {
        (Ok(()), Ok(())) => ("ok".to_string(), String::new()),
        (Ok(()), Err(error)) => ("failed".to_string(), error.to_string()),
        (Err(error), Ok(())) => ("failed".to_string(), error.to_string()),
        (Err(a), Err(b)) => (
            "failed".to_string(),
            format!("allow-rename: {a}; automatic-rename: {b}"),
        ),
    };
    (result, stderr)
}

/// A-55: audit the rename-lockdown outcome to the event log. Failure does not
/// abort the launcher; record ok/failed + tmux stderr for regression triage.
fn write_window_rename_lockdown_event(workspace: &Path, result: &str, stderr: &str) {
    write_leader_startup_prompt_event(
        workspace,
        "leader.launcher.window_rename_lockdown",
        serde_json::json!({
            "result": result,
            "tmux_stderr": stderr,
        }),
    );
}

#[expect(clippy::result_large_err, reason = "LeaderError exposes PromptError by value")]
fn ensure_tmux_installed() -> Result<(), LeaderError> {
    match Command::new("tmux").arg("-V").output() {
        Ok(output) if output.status.success() => Ok(()),
        Ok(_) | Err(_) => Err(LeaderError::Start(
            "tmux is not installed; install tmux 3.3+ or start the leader from an existing tmux pane"
                .to_string(),
        )),
    }
}

fn provider_command_name(provider: Provider) -> &'static str {
    match provider {
        Provider::Claude | Provider::ClaudeCode => "claude",
        Provider::Codex => "codex",
        // §B leader 入口接缝(设计 design.md line 40):`team-agent copilot` 启 leader
        // 即 spawn 真 copilot 命令;B5 session 名前缀 `team-agent-leader-copilot-*`
        // (leader/start.rs:192-204 派生)自动覆盖前缀保护。
        Provider::Copilot => "copilot",
        Provider::GeminiCli => "gemini",
        Provider::Grok => "grok",
        Provider::Agy => "agy",
        Provider::Pi => "pi",
        Provider::Fake => "fake",
    }
}

#[expect(clippy::result_large_err, reason = "LeaderError exposes PromptError by value")]
fn tmux_session_exists(workspace: &Path, session: &SessionName) -> Result<bool, LeaderError> {
    // Phase 1d Batch 6: factory tmux workspace helper for
    // grep-visibility. Tmux-only anchor (managed leader session lookup).
    crate::transport_factory::tmux_workspace_transport(workspace)
        .has_session(session)
        .map_err(|e| LeaderError::Start(format!("tmux has-session failed: {e}")))
}

fn merged_exec_env(leader_env: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut env: BTreeMap<String, String> = std::env::vars()
        .filter(|(key, _)| !crate::layout::worker_env::framework_identity(key)).collect();
    env.extend(
        leader_env
            .iter()
            .map(|(key, value)| (key.clone(), value.clone())),
    );
    env
}


#[cfg(test)]
use crate::temp_workspace as startup_trust_workspace;

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::Path;
    use std::sync::Mutex;

    use crate::leader::{
        LeaderIdentity, LeaderLaunchSocket, LeaderSessionUuidSource, LeaderStartMode,
        LeaderStartPlan,
    };
    use crate::model::enums::PaneLiveness;
    use crate::model::ids::{LeaderSessionUuid, TeamKey};
    use crate::provider::{Provider, COPILOT_READY_MARKER, COPILOT_TRUST_PROMPT_MARKER};
    use crate::transport::{ BackendKind, CaptureRange, CapturedText, InjectStage, Key, PaneField, PaneId, PaneInfo, SessionName, SpawnResult, Target, Transport, TransportError, WindowName };

    use super::{
        clear_managed_leader_receiver_pane, ensure_managed_provider_live_after_attach,
        execute_leader_plan_after_ambient_authority, format_launcher_failure,
        handle_exec_provider_startup_prompts,
        lock_down_window_rename, managed_client_argv, managed_leader_window_from_occupied,
        persist_exec_provider_leader_binding, persist_managed_leader_binding,
        write_window_rename_lockdown_event, ManagedClientAttachMode, VerifiedAmbientPaneAuthority,
    };

    struct ScriptedTransport {
        screens: Mutex<Vec<String>>,
        sent: Mutex<Vec<(Target, Vec<Key>)>>,
        liveness: PaneLiveness,
        exit_status: Option<u8>,
        targets: Vec<PaneInfo>,
        window_options: Mutex<Vec<(String, String)>>,
        window_option_error: Mutex<Option<String>>,
        kills: Mutex<Vec<String>>,
        windows: Mutex<Vec<WindowName>>,
    }

    impl ScriptedTransport {
        fn new(screens: Vec<String>) -> Self {
            Self {
                screens: Mutex::new(screens),
                sent: Mutex::new(Vec::new()),
                liveness: PaneLiveness::Unknown,
                exit_status: None,
                targets: Vec::new(),
                window_options: Mutex::new(Vec::new()),
                window_option_error: Mutex::new(None),
                kills: Mutex::new(Vec::new()),
                windows: Mutex::new(Vec::new()),
            }
        }

        fn with_liveness(liveness: PaneLiveness) -> Self {
            Self {
                screens: Mutex::new(Vec::new()),
                sent: Mutex::new(Vec::new()),
                liveness,
                exit_status: None,
                targets: Vec::new(),
                window_options: Mutex::new(Vec::new()),
                window_option_error: Mutex::new(None),
                kills: Mutex::new(Vec::new()),
                windows: Mutex::new(Vec::new()),
            }
        }

        fn with_liveness_and_targets(liveness: PaneLiveness, targets: Vec<PaneInfo>) -> Self {
            Self {
                screens: Mutex::new(Vec::new()),
                sent: Mutex::new(Vec::new()),
                liveness,
                exit_status: None,
                targets,
                window_options: Mutex::new(Vec::new()),
                window_option_error: Mutex::new(None),
                kills: Mutex::new(Vec::new()),
                windows: Mutex::new(Vec::new()),
            }
        }

        /// A-55: a ScriptedTransport whose `set_window_option` always fails with
        /// the given tmux stderr — proves the lockdown never aborts the launcher.
        fn with_window_option_error(error: &str) -> Self {
            Self {
                screens: Mutex::new(Vec::new()),
                sent: Mutex::new(Vec::new()),
                liveness: PaneLiveness::Unknown,
                exit_status: None,
                targets: Vec::new(),
                window_options: Mutex::new(Vec::new()),
                window_option_error: Mutex::new(Some(error.to_string())),
                kills: Mutex::new(Vec::new()),
                windows: Mutex::new(Vec::new()),
            }
        }

        fn sent(&self) -> Vec<(Target, Vec<Key>)> {
            match self.sent.lock() {
                Ok(guard) => guard.clone(),
                Err(poisoned) => poisoned.into_inner().clone(),
            }
        }

        /// All `set-window-option option value` pairs, in call order.
        fn window_options(&self) -> Vec<(String, String)> {
            match self.window_options.lock() {
                Ok(guard) => guard.clone(),
                Err(poisoned) => poisoned.into_inner().clone(),
            }
        }

        fn record_kill(&self, action: &str) {
            match self.kills.lock() {
                Ok(mut guard) => guard.push(action.to_string()),
                Err(poisoned) => poisoned.into_inner().push(action.to_string()),
            }
        }

        fn kills(&self) -> Vec<String> {
            match self.kills.lock() {
                Ok(guard) => guard.clone(),
                Err(poisoned) => poisoned.into_inner().clone(),
            }
        }
    }

    impl Transport for ScriptedTransport {
        fn kind(&self) -> BackendKind {
            BackendKind::Tmux
        }

        fn spawn_first(
            &self,
            _session: &SessionName,
            _window: &WindowName,
            _argv: &[String],
            _cwd: &Path,
            _env: &BTreeMap<String, String>,
        ) -> Result<SpawnResult, TransportError> {
            Err(TransportError::Io(std::io::Error::other(
                "spawn_first not used by startup-prompt test",
            )))
        }

        fn spawn_into(
            &self,
            _session: &SessionName,
            _window: &WindowName,
            _argv: &[String],
            _cwd: &Path,
            _env: &BTreeMap<String, String>,
        ) -> Result<SpawnResult, TransportError> {
            Err(TransportError::Io(std::io::Error::other(
                "spawn_into not used by startup-prompt test",
            )))
        }


        fn send_keys(&self, target: &Target, keys: &[Key]) -> Result<(), TransportError> {
            match self.sent.lock() {
                Ok(mut guard) => guard.push((target.clone(), keys.to_vec())),
                Err(poisoned) => poisoned.into_inner().push((target.clone(), keys.to_vec())),
            }
            Ok(())
        }

        fn capture(
            &self,
            _target: &Target,
            range: CaptureRange,
        ) -> Result<CapturedText, TransportError> {
            let text = match self.screens.lock() {
                Ok(mut guard) => {
                    if guard.is_empty() {
                        String::new()
                    } else {
                        guard.remove(0)
                    }
                }
                Err(poisoned) => {
                    let mut guard = poisoned.into_inner();
                    if guard.is_empty() {
                        String::new()
                    } else {
                        guard.remove(0)
                    }
                }
            };
            Ok(CapturedText { text, range })
        }

        fn query(
            &self,
            _target: &Target,
            _field: PaneField,
        ) -> Result<Option<String>, TransportError> {
            Ok(None)
        }

        fn liveness(&self, _pane: &PaneId) -> Result<PaneLiveness, TransportError> {
            Ok(self.liveness)
        }

        fn provider_exit_status(&self, _pane: &PaneId) -> Result<Option<u8>, TransportError> {
            Ok(self.exit_status)
        }

        fn list_targets(&self) -> Result<Vec<PaneInfo>, TransportError> {
            Ok(self.targets.clone())
        }

        fn has_session(&self, _session: &SessionName) -> Result<bool, TransportError> {
            Ok(false)
        }

        fn list_windows(&self, _session: &SessionName) -> Result<Vec<WindowName>, TransportError> {
            match self.windows.lock() {
                Ok(guard) => Ok(guard.clone()),
                Err(poisoned) => Ok(poisoned.into_inner().clone()),
            }
        }


        fn set_window_option(
            &self,
            _session: &SessionName,
            _window: &WindowName,
            option: &str,
            value: &str,
        ) -> Result<(), TransportError> {
            if let Some(stderr) = self
                .window_option_error
                .lock()
                .ok()
                .and_then(|guard| guard.clone())
            {
                return Err(TransportError::Subprocess {
                    argv: vec!["tmux".to_string(), "set-window-option".to_string()],
                    code: Some(1),
                    stderr,
                });
            }
            match self.window_options.lock() {
                Ok(mut guard) => guard.push((option.to_string(), value.to_string())),
                Err(poisoned) => poisoned
                    .into_inner()
                    .push((option.to_string(), value.to_string())),
            }
            Ok(())
        }


        fn kill_session(&self, session: &SessionName) -> Result<(), TransportError> {
            self.record_kill(&format!("kill_session:{}", session.as_str()));
            Ok(())
        }

        fn kill_window(&self, target: &Target) -> Result<(), TransportError> {
            self.record_kill(&format!("kill_window:{target:?}"));
            match self.windows.lock() {
                Ok(mut guard) => guard.clear(),
                Err(poisoned) => poisoned.into_inner().clear(),
            }
            Ok(())
        }

    }

    fn managed_spawn_result() -> SpawnResult {
        SpawnResult {
            pane_id: PaneId::new("%42"),
            session: SessionName::new("team-agent-leader-claude_code-demo"),
            window: WindowName::new("claude_code"),
            child_pid: Some(1234),
        }
    }

    fn managed_pane_info(spawned: &SpawnResult) -> PaneInfo {
        PaneInfo {
            pane_id: spawned.pane_id.clone(),
            session: spawned.session.clone(),
            window_index: Some(0),
            window_name: Some(spawned.window.clone()),
            pane_index: Some(0),
            tty: None,
            current_command: Some("claude".to_string()),
            current_path: None,
            active: true,
            pane_pid: spawned.child_pid,
            leader_env: BTreeMap::new(),
        }
    }

    #[test]
    fn managed_attach_success_requires_live_provider_pane() -> crate::TestResult {
        let spawned = managed_spawn_result();
        let transport = ScriptedTransport::with_liveness(PaneLiveness::Dead);

        let err = ensure_managed_provider_live_after_attach(&transport, &spawned)
            .err().ok_or("dead provider pane must fail managed launch")?;

        let text = err.to_string();
        assert!(
            text.contains("managed leader provider pane is not running"),
            "{text}"
        );
        assert!(text.contains("%42"), "{text}");
        assert!(text.contains("claude_code"), "{text}");
        Ok(())
    }

    #[test]
    fn managed_attach_success_accepts_live_provider_pane() -> crate::TestResult {
        let spawned = managed_spawn_result();
        let transport = ScriptedTransport::with_liveness(PaneLiveness::Live);

        ensure_managed_provider_live_after_attach(&transport, &spawned)
            .map_err(|e| format!("live provider pane keeps managed launch successful: {e:?}"))?;
        Ok(())
    }

    #[test]
    fn managed_attach_success_uses_target_scan_when_liveness_unknown() -> crate::TestResult {
        let spawned = managed_spawn_result();
        let transport = ScriptedTransport::with_liveness_and_targets(
            PaneLiveness::Unknown,
            vec![managed_pane_info(&spawned)],
        );

        ensure_managed_provider_live_after_attach(&transport, &spawned)
            .map_err(|e| format!("target scan can prove provider pane is still live: {e:?}"))?;
        Ok(())
    }

    struct EnvGuard {
        saved: Vec<(&'static str, Option<String>)>,
    }

    impl EnvGuard {
        fn set(vars: &[(&'static str, Option<&str>)]) -> Self {
            let saved = vars
                .iter()
                .map(|(key, _)| (*key, std::env::var(key).ok()))
                .collect::<Vec<_>>();
            for (key, value) in vars {
                unsafe {
                    match value {
                        Some(value) => std::env::set_var(key, value),
                        None => std::env::remove_var(key),
                    }
                }
            }
            Self { saved }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (key, value) in self.saved.drain(..).rev() {
                unsafe {
                    match value {
                        Some(value) => std::env::set_var(key, value),
                        None => std::env::remove_var(key),
                    }
                }
            }
        }
    }

    #[test]
    #[serial_test::serial(env)]
    fn external_exec_provider_publishes_complete_binding_before_provider_exec() -> crate::TestResult {
        let _home = crate::cli::IsolatedHome::enter("leader");
        let workspace = exec_binding_workspace()?;
        let (mut plan, authority) = exec_binding_fixture(&workspace)?;
        let state_path = crate::state::persist::runtime_state_path(&workspace);
        plan.is_external_leader = true;
        plan.argv = vec![
            "sh".into(),
            "-c".into(),
            format!(
                "test -f {path} && grep -q is_external_leader {path} && grep -q pane_id {path}",
                path = crate::cli::shell_quote(&state_path.to_string_lossy()),
            ),
        ];
        let outcome =
            execute_leader_plan_after_ambient_authority(&plan, &workspace, Some(&authority))?;
        assert_eq!(outcome.status, crate::leader::LeaderLaunchStatus::Exited);
        let state =
            crate::state::persist::load_runtime_state_without_migrations(&workspace)?;
        assert_eq!(state["is_external_leader"], serde_json::json!(true));
        assert_eq!(
            state["teams"]["current"]["is_external_leader"],
            serde_json::json!(true)
        );
        let receiver = &state["teams"]["current"]["leader_receiver"];
        assert_eq!(receiver["pane_id"], serde_json::json!("%77"));
        assert_eq!(receiver["tmux_socket"], serde_json::json!(authority.endpoint));
        assert_eq!(receiver["session_name"], serde_json::json!("cursor-gate-leader"));
        std::fs::remove_dir_all(workspace)?;
        Ok(())
    }

    #[test]
    fn inception_refuses_corrupt_state_without_panic_or_publication() -> crate::TestResult {
        for raw in ["[]", "null", "42"] {
            let workspace = exec_binding_workspace()?;
            let (plan, authority) = exec_binding_fixture(&workspace)?;
            let path = crate::state::persist::runtime_state_path(&workspace);
            std::fs::create_dir_all(path.parent().ok_or("parent directory")?)?;
            std::fs::write(&path, raw)?;
            let error = persist_exec_provider_leader_binding(&plan, &workspace, &authority, true)
                .err().ok_or("expected an error")?;
            assert!(error.to_string().contains("runtime state must be a JSON object"));
            assert_eq!(std::fs::read_to_string(path)?, raw);
            std::fs::remove_dir_all(workspace)?;
        }
        Ok(())
    }

    #[test]
    fn attach_session_is_navigation_without_binding_or_topology_mutation() -> crate::TestResult {
        let workspace = exec_binding_workspace()?;
        let (mut plan, _) = exec_binding_fixture(&workspace)?;
        plan.mode = LeaderStartMode::AttachExisting;
        plan.is_external_leader = true;
        plan.argv = vec!["true".into()];
        let path = crate::state::persist::runtime_state_path(&workspace);
        std::fs::create_dir_all(path.parent().ok_or("parent directory")?)?;
        let before = br#"{"session_name":"workers","team_owner":{"pane_id":"%7","tmux_socket":"other-socket"}}"#;
        std::fs::write(&path, before)?;
        execute_leader_plan_after_ambient_authority(&plan, &workspace, None)?;
        assert_eq!(std::fs::read(path)?, before);
        std::fs::remove_dir_all(workspace)?;
        Ok(())
    }

    fn exec_binding_fixture(workspace: &Path) -> crate::TestResult<(LeaderStartPlan, VerifiedAmbientPaneAuthority)> {
        let identity = LeaderIdentity {
            leader_session_uuid: LeaderSessionUuid::derive(
                "fp", &workspace.to_string_lossy(), "tester", "current",
            )?,
            leader_session_uuid_source: LeaderSessionUuidSource::Derived,
            machine_fingerprint: "fp".into(), workspace_abspath: workspace.into(),
            os_user: "tester".into(), team_id: TeamKey::new("current"),
        };
        let plan = LeaderStartPlan {
            mode: LeaderStartMode::ExecProvider, provider: Provider::Pi,
            workspace: workspace.into(), socket: LeaderLaunchSocket::Workspace,
            session_name: None, argv: vec![], provider_argv: vec!["pi".into()],
            leader_prompt: None, session_capture: None, leader_window: None,
            is_external_leader: false, leader_env: BTreeMap::new(),
            identity: Some(identity), detached: false,
        };
        let authority = VerifiedAmbientPaneAuthority {
            observed: PaneInfo {
                pane_id: PaneId::new("%77"), session: SessionName::new("cursor-gate-leader"),
                window_index: Some(0), window_name: Some(WindowName::new("pi")),
                pane_index: Some(0), tty: Some("/dev/ttys077".into()),
                current_command: Some("pi".into()), current_path: Some(workspace.into()),
                active: true, pane_pid: None, leader_env: BTreeMap::new(),
            },
            endpoint: "/private/tmp/fixture-exec-leader.sock".into(),
        };
        Ok((plan, authority))
    }

    fn exec_binding_workspace() -> crate::TestResult<std::path::PathBuf> {
        let workspace = std::env::temp_dir().join(format!("ta-exec-bootstrap-{}-{}",
            std::process::id(), std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?.as_nanos()));
        std::fs::create_dir(&workspace)?;
        Ok(workspace)
    }

    #[test]
    #[serial_test::serial(env)]
    fn exec_provider_non_prefixed_receiver_produces_fresh_quick_start_bootstrap() -> crate::TestResult {
        let _home = crate::cli::IsolatedHome::enter("leader");
        let workspace = exec_binding_workspace()?;
        let (plan, authority) = exec_binding_fixture(&workspace)?;
        persist_exec_provider_leader_binding(&plan, &workspace, &authority, false)?;
        let state = crate::state::persist::load_runtime_state(&workspace)?;
        let before = state.clone();
        assert!(state["session_name"].is_null());
        assert!(state["teams"]["current"]["session_name"].is_null());
        assert_eq!(state["teams"]["current"]["leader_receiver"]["session_name"], "cursor-gate-leader");
        assert!(!crate::lifecycle::launch::quick_start_has_runtime_for_test(&state, "current"));
        assert_eq!(state, before);
        std::fs::remove_dir_all(workspace)?;
        Ok(())
    }

    #[test]
    #[serial_test::serial(env)]
    fn exec_provider_preserves_existing_workers_and_never_clears_runtime_markers() -> crate::TestResult {
        let _home = crate::cli::IsolatedHome::enter("leader");
        for status in ["running", "stopped", "unknown"] {
            let workspace = exec_binding_workspace()?;
            let (plan, authority) = exec_binding_fixture(&workspace)?;
            let path = crate::state::persist::runtime_state_path(&workspace);
            std::fs::create_dir_all(path.parent().ok_or("parent directory")?)?;
            std::fs::write(
                &path,
                serde_json::json!({
                    "active_team_key":"current", "session_name":"team-existing-workers",
                    "spec_path":"/fixture/spec.yml", "team_dir":"/fixture/roles",
                    "agents":{"worker":{"agent_id":"worker","provider":"pi","status":status}},
                    "tasks":[{"task_id":"existing-task"}],
                })
                .to_string(),
            )?;
            persist_exec_provider_leader_binding(&plan, &workspace, &authority, false)?;
            let state = crate::state::persist::load_runtime_state(&workspace)?;
            for row in [&state, &state["teams"]["current"]] {
                assert_eq!(row["session_name"], "team-existing-workers");
                assert_eq!(row["agents"]["worker"]["status"], status);
                assert_eq!(row["spec_path"], "/fixture/spec.yml");
                assert_eq!(row["team_dir"], "/fixture/roles");
                assert_eq!(row["tasks"][0]["task_id"], "existing-task");
            }
            // Ownership writers update only the canonical team record, not the
            // legacy root view that retains the existing worker runtime.
            assert_eq!(
                state["teams"]["current"]["leader_receiver"]["session_name"],
                "cursor-gate-leader"
            );
            assert!(state["leader_receiver"].is_null());
            assert!(crate::lifecycle::launch::quick_start_has_runtime_for_test(
                &state, "current"
            ));
            std::fs::remove_dir_all(workspace)?;
        }
        Ok(())
    }

    #[test]
    #[serial_test::serial(env)]
    fn default_exec_provider_persists_current_pane_binding_before_provider_exec() -> crate::TestResult {
        let _home = crate::cli::IsolatedHome::enter("leader");
        let workspace =
            std::env::temp_dir().join(format!("ta-current-pane-pre-exec-{}", std::process::id()));
        std::fs::create_dir_all(&workspace)?;
        let state_path = crate::state::persist::runtime_state_path(&workspace);
        let command = format!(
            "test -f {path} && grep -q leader_receiver {path}",
            path = crate::cli::shell_quote(&state_path.to_string_lossy())
        );
        let _env = EnvGuard::set(&[
            ("TMUX", Some("/private/tmp/tmux-501/default,88432,187")),
            ("TMUX_PANE", Some("%77")),
        ]);
        let identity = LeaderIdentity {
            leader_session_uuid: LeaderSessionUuid::derive(
                "fp",
                &workspace.to_string_lossy(),
                "tester",
                "current",
            )?,
            leader_session_uuid_source: LeaderSessionUuidSource::Derived,
            machine_fingerprint: "fp".to_string(),
            workspace_abspath: workspace.clone(),
            os_user: "tester".to_string(),
            team_id: TeamKey::new("current"),
        };
        let plan = LeaderStartPlan {
            mode: LeaderStartMode::ExecProvider,
            provider: Provider::Fake,
            workspace: workspace.clone(),
            socket: LeaderLaunchSocket::Workspace,
            session_name: None,
            argv: vec!["sh".to_string(), "-c".to_string(), command],
            provider_argv: vec!["fake".to_string()],
            leader_prompt: None,
            session_capture: None,
            leader_window: None,
            is_external_leader: false,
            leader_env: BTreeMap::new(),
            identity: Some(identity),
            detached: false,
        };

        let authority = VerifiedAmbientPaneAuthority {
            observed: PaneInfo {
                pane_id: PaneId::new("%77"),
                session: SessionName::new("team-agent-leader-current"),
                window_index: Some(0),
                window_name: Some(WindowName::new("codex")),
                pane_index: Some(0),
                tty: Some("/dev/ttys077".to_string()),
                current_command: Some("codex".to_string()),
                current_path: Some(workspace.clone()),
                active: true,
                pane_pid: None,
                leader_env: BTreeMap::new(),
            },
            endpoint: "/private/tmp/tmux-501/default".to_string(),
        };
        let outcome =
            execute_leader_plan_after_ambient_authority(&plan, &workspace, Some(&authority))
                .map_err(|e| format!("current pane binding must be present before provider argv runs: {e:?}"))?;

        assert_eq!(outcome.status, crate::leader::LeaderLaunchStatus::Exited);
        let state = crate::state::persist::load_runtime_state(&workspace)?;
        assert_eq!(state["is_external_leader"], serde_json::json!(false));
        // Stage 3d: canonical owner/receiver at teams.<team_key>.
        assert_eq!(
            state["teams"]["current"]["leader_receiver"]["pane_id"],
            serde_json::json!("%77")
        );
        assert_eq!(
            state["teams"]["current"]["leader_receiver"]["tmux_socket"],
            serde_json::json!("/private/tmp/tmux-501/default")
        );
        assert_eq!(
            state["teams"]["current"]["team_owner"]["pane_id"],
            serde_json::json!("%77")
        );
        assert_eq!(
            state["leader_client"]["attach_mode"],
            serde_json::json!("exec-provider")
        );
        let _ = std::fs::remove_dir_all(&workspace);
        Ok(())
    }

    #[test]
    fn claude_leader_numbered_negative_default_gets_no_keys_or_handled_prompt() {
        let workspace = super::startup_trust_workspace::TempWorkspace::new("ta-d2", "leader-numbered");
        let transport = ScriptedTransport::new(vec![
            "Is this a project you created or one you trust?\n  1. Yes, I trust this folder\n❯ 2. No, exit".into(),
            "Claude Code v2\n❯".into(),
        ]);
        let outcome = handle_exec_provider_startup_prompts(
            Provider::Claude, workspace.path(), "%0", &transport, 2, 0.0,
        );
        assert!(transport.sent().is_empty());
        assert!(outcome.handled.is_empty());
    }

    #[test]
    fn claude_leader_unnumbered_negative_default_gets_no_keys() {
        let workspace = super::startup_trust_workspace::TempWorkspace::new("ta-d2", "leader-unnumbered");
        let transport = ScriptedTransport::new(vec![
            "Is this a project you created or one you trust?\n❯ No, exit\n  Yes, I trust this folder".into(),
            "Claude Code v2\n❯".into(),
        ]);
        let outcome = handle_exec_provider_startup_prompts(
            Provider::ClaudeCode, workspace.path(), "%0", &transport, 2, 0.0,
        );
        assert!(transport.sent().is_empty());
        assert!(outcome.handled.is_empty());
    }

    #[test]
    fn claude_leader_selected_yes_gets_exactly_one_enter() {
        for provider in [Provider::Claude, Provider::ClaudeCode] {
            let workspace = super::startup_trust_workspace::TempWorkspace::new("ta-d2", "leader-yes");
            let transport = ScriptedTransport::new(vec![
                "Is this a project you created or one you trust?\n❯ 1. Yes, I trust this folder\n  2. No, exit".into(),
                "Claude Code v2\n❯".into(),
            ]);
            let outcome = handle_exec_provider_startup_prompts(
                provider, workspace.path(), "%0", &transport, 2, 0.0,
            );
            assert_eq!(transport.sent(), vec![(Target::Pane(PaneId::new("%0")), vec![Key::Enter])]);
            assert_eq!(outcome.handled.len(), 1);
            assert_eq!(outcome.handled[0].prompt, "claude_workspace_trust");
            assert_eq!(outcome.handled[0].action, "sent_enter");
        }
    }

    #[test]
    fn exec_provider_leader_startup_prompt_handler_reuses_copilot_adapter() {
        let transport = ScriptedTransport::new(vec![
            COPILOT_TRUST_PROMPT_MARKER.to_string(),
            COPILOT_READY_MARKER.to_string(),
        ]);
        let workspace =
            std::env::temp_dir().join(format!("ta_rs_red2_leader_startup_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&workspace);

        let outcome = handle_exec_provider_startup_prompts(
            Provider::Copilot,
            &workspace,
            "%0",
            &transport,
            5,
            0.0,
        );

        assert_eq!(outcome.handled.len(), 1);
        assert_eq!(outcome.handled[0].prompt, "copilot_workspace_trust");
        assert_eq!(outcome.handled[0].action, "sent_enter_yes_session");
        let sent = transport.sent();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0, Target::Pane(PaneId::new("%0")));
        assert_eq!(sent[0].1, vec![Key::Enter]);
    }


    // ═══════════════════════════════════════════════════════════════════
    // 0.4.10+ mirror-session fix v2 (option B: independent session per launch).
    //
    // The managed selector reuses a live provider leader prefix when present;
    // its no-candidate fallback appends a per-launch nonce.
    // ═══════════════════════════════════════════════════════════════════

    #[test]
    fn managed_leader_session_name_carries_leader_prefix() {
        // Protection invariant: every session name returned by the
        // managed path must still match LEADER_SESSION_PREFIX so the
        // shutdown / cli/mod.rs prefix matchers still classify it as a
        // leader session.
        let workspace =
            std::env::temp_dir().join(format!("ta_rs_mgr_prefix_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&workspace);
        let name = super::managed_leader_session_name(Provider::ClaudeCode, &workspace);
        assert!(
            name.as_str()
                .starts_with(super::super::LEADER_SESSION_PREFIX),
            "managed session name must carry LEADER_SESSION_PREFIX (`{}`); \
             got `{}`",
            super::super::LEADER_SESSION_PREFIX,
            name.as_str()
        );
        assert!(
            name.as_str().contains("claude_code"),
            "managed session name must include provider wire; got `{}`",
            name.as_str()
        );
        let _ = std::fs::remove_dir_all(&workspace);
    }

    #[test]
    fn managed_leader_session_name_is_unique_per_call() {
        // Two consecutive calls must return DIFFERENT names — the
        // per-launch nonce defeats the mirror-session bug.
        let workspace =
            std::env::temp_dir().join(format!("ta_rs_mgr_unique_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&workspace);
        let a = super::managed_leader_session_name(Provider::ClaudeCode, &workspace);
        // Sleep > 1ns to ensure epoch_nanos advances even on coarse clocks.
        std::thread::sleep(std::time::Duration::from_millis(1));
        let b = super::managed_leader_session_name(Provider::ClaudeCode, &workspace);
        assert_ne!(
            a.as_str(),
            b.as_str(),
            "two managed launches in the same workspace must get \
             DIFFERENT session names (mirror-session fix v2); got \
             `{}` vs `{}`",
            a.as_str(),
            b.as_str()
        );
        let _ = std::fs::remove_dir_all(&workspace);
    }

    #[test]
    fn leader_session_name_is_stable_across_calls() {
        // External / attach paths must keep the stable workspace-keyed
        // name — `--attach-session <name>` reattach would break if the
        // name varied per call.
        let workspace =
            std::env::temp_dir().join(format!("ta_rs_lsn_stable_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&workspace);
        let a = super::leader_session_name(Provider::ClaudeCode, &workspace);
        let b = super::leader_session_name(Provider::ClaudeCode, &workspace);
        assert_eq!(
            a.as_str(),
            b.as_str(),
            "leader_session_name must be deterministic per workspace \
             (external/attach paths depend on stability); got `{}` vs `{}`",
            a.as_str(),
            b.as_str()
        );
        let _ = std::fs::remove_dir_all(&workspace);
    }

    // Tombstone for `managed_path_uses_nonce_session_name_grep_guard`: A-22
    // replaced that implementation-shape assertion with the contract guard
    // below. Keep the old name here for audit/search provenance.
    #[test]
    fn a22_launch_session_inception_never_reuses_a_sibling() -> crate::TestResult {
        let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let start_rs = manifest.join("src").join("leader").join("start.rs");
        let contents = std::fs::read_to_string(&start_rs).map_err(|e| format!("read leader/start.rs: {e:?}"))?;
        let start = contents
            .find("fn leader_start_plan_with_ambient_authority(")
            .ok_or("leader_start_plan_with_ambient_authority must exist")?;
        let end = contents[start + 1..]
            .find("\nfn ")
            .map(|offset| start + 1 + offset)
            .unwrap_or(contents.len());
        let body = &contents[start..end];
        assert!(
            body.contains("managed_leader_session_for_launch(provider, workspace)"),
            "managed launch must use independent inception; body excerpt: {body}"
        );
        assert!(
            body.contains("leader_session_name(provider, workspace)"),
            "leader_start_plan must keep leader_session_name on the \
             external/attach paths; body excerpt: {body}"
        );
        let workspace =
            std::env::temp_dir().join(format!("ta_rs_a22_contract_{}", std::process::id()));
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
        let launches: Vec<_> = (0..8).map(|_| {
            let workspace = workspace.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                super::managed_leader_session_for_launch(Provider::ClaudeCode, &workspace)
                    .as_str().to_owned()
            })
        }).collect();
        let names: std::collections::BTreeSet<_> = launches.into_iter()
            .map(|launch| launch.join().map_err(|_| "launch thread panicked"))
            .collect::<Result<_, _>>()?;
        assert_eq!(names.len(), 8, "simultaneous inceptions must have independent sessions");
        let _ = std::fs::remove_dir_all(workspace);
        Ok(())
    }

    #[test]
    fn a22_launch_session_without_candidate_gets_nonce() {
        let workspace =
            std::env::temp_dir().join(format!("ta_rs_a22_nonce_{}", std::process::id()));
        let fresh = super::managed_leader_session_for_launch(Provider::ClaudeCode, &workspace);
        assert!(
            fresh.as_str().starts_with("team-agent-leader-claude_code-"),
            "no candidate must create a leader-prefixed managed session: {}",
            fresh.as_str()
        );
        assert_ne!(
            fresh.as_str(),
            super::leader_session_name(Provider::ClaudeCode, &workspace).as_str(),
            "managed fallback must carry a per-launch nonce"
        );
        let _ = std::fs::remove_dir_all(workspace);
    }

    #[test]
    fn a22_external_attach_session_name_remains_stable() {
        let workspace =
            std::env::temp_dir().join(format!("ta_rs_a22_external_{}", std::process::id()));
        let stable = super::leader_session_name(Provider::ClaudeCode, &workspace);
        assert_eq!(
            stable.as_str(),
            super::leader_session_name(Provider::ClaudeCode, &workspace).as_str(),
            "external/attach paths must keep the stable workspace-keyed session name"
        );
        let _ = std::fs::remove_dir_all(workspace);
    }

    #[test]
    fn launcher_failure_redacts_credentials_before_persistence() {
        let failure = format_launcher_failure(
            "1",
            false,
            "open terminal failed: not a terminal API_TOKEN=secret-value \
             Authorization: Bearer abcdefghijklmnopqrstuvwxyz",
        );

        assert!(failure.contains("stderr_class=not_a_terminal"));
        assert!(failure.contains("[REDACTED]"));
        assert!(!failure.contains("secret-value"));
        assert!(!failure.contains("abcdefghijklmnopqrstuvwxyz"));
    }


    #[test]
    fn managed_leader_launch_disables_window_rename() {
        let transport = ScriptedTransport::with_liveness(PaneLiveness::Live);
        let session = SessionName::new("team-agent-leader-claude_code-demo");
        let window = WindowName::new("claude_code");

        let (result, stderr) = lock_down_window_rename(&transport, &session, &window);

        assert_eq!(result, "ok", "both set-window-option calls must succeed");
        assert!(stderr.is_empty());
        let options = transport.window_options();
        assert_eq!(
            options,
            vec![
                ("allow-rename".to_string(), "off".to_string()),
                ("automatic-rename".to_string(), "off".to_string()),
            ],
            "both rename lockdown options must be issued, in order"
        );
    }

    #[test]
    fn launcher_survives_set_window_option_failure() -> crate::TestResult {
        let workspace =
            std::env::temp_dir().join(format!("ta-rename-lockdown-fail-{}", std::process::id()));
        std::fs::create_dir_all(&workspace)?;
        let transport = ScriptedTransport::with_window_option_error(
            "set-window-option: unknown option: allow-rename",
        );
        let session = SessionName::new("team-agent-leader-claude_code-demo");
        let window = WindowName::new("claude_code");

        // Lockdown must NOT abort the launcher: it returns a failed outcome
        // (recorded for audit) instead of propagating an error.
        let (result, stderr) = lock_down_window_rename(&transport, &session, &window);

        assert_eq!(
            result, "failed",
            "a set-window-option failure is audited, not fatal"
        );
        assert!(
            stderr.contains("unknown option"),
            "tmux stderr must surface in the audit payload: {stderr}"
        );

        // The audit event lands in the workspace event log with result=failed.
        write_window_rename_lockdown_event(&workspace, &result, &stderr);
        let events = crate::event_log::EventLog::new(&workspace).tail(0)?;
        let lockdown = events
            .iter()
            .find(|event| event["event"] == "leader.launcher.window_rename_lockdown")
            .ok_or("rename_lockdown event must be written even on failure")?;
        assert_eq!(lockdown["result"], "failed");
        assert!(
            lockdown["tmux_stderr"]
                .as_str()
                .unwrap_or_default()
                .contains("unknown option"),
            "event must carry tmux stderr for regression triage: {lockdown}"
        );

        std::fs::remove_dir_all(&workspace).ok();
        Ok(())
    }

    #[test]
    fn cleanup_managed_leader_kills_own_window_not_server() -> crate::TestResult {
        let workspace =
            std::env::temp_dir().join(format!("ta-cleanup-own-window-{}", std::process::id()));
        std::fs::create_dir_all(&workspace)?;
        let spawned = managed_spawn_result();
        let transport = ScriptedTransport::with_liveness(PaneLiveness::Live);
        super::cleanup_managed_leader_resources(
            &transport,
            &spawned.session,
            &spawned,
            false,
            &workspace,
            "test_own_window",
        );
        let kills = transport.kills();
        assert!(
            kills.iter().any(|k| k.starts_with("kill_window:")),
            "cleanup must kill the launched window: {kills:?}"
        );
        assert!(
            !kills.iter().any(|k| k == "kill_server"),
            "cleanup must not kill-server: {kills:?}"
        );
        let _ = std::fs::remove_dir_all(&workspace);
        Ok(())
    }

    #[test]
    fn cleanup_managed_leader_clears_stale_pane_pointer() -> crate::TestResult {
        let workspace =
            std::env::temp_dir().join(format!("ta-cleanup-pane-pointer-{}", std::process::id()));
        std::fs::create_dir_all(workspace.join(".team").join("runtime"))?;
        let state = serde_json::json!({
            "active_team_key": "current",
            "teams": {
                "current": {
                    "leader_receiver": {
                        "status": "attached",
                        "pane_id": "%42",
                        "pane": "%42",
                        "pane_pid": std::process::id(),
                        "pane_birth_identity": crate::lifecycle::carrier::birth_identity(std::process::id()),
                        "tmux_socket": crate::tmux_backend::socket_path_for_workspace(&workspace).ok_or("missing socket path for workspace")?
                    },
                    "team_owner": { "pane_id": "%42" }
                }
            }
        });
        std::fs::write(
            crate::state::persist::runtime_state_path(&workspace),
            serde_json::to_vec_pretty(&state)?,
        )?;
        super::clear_managed_leader_receiver_pane(&workspace, "%42");
        let loaded = crate::state::persist::load_runtime_state(&workspace)?;
        let recv = &loaded["teams"]["current"]["leader_receiver"];
        assert_eq!(recv["status"], serde_json::json!("exited"));
        assert!(
            recv.get("pane_id").is_none(),
            "dangling pane_id must be gone: {recv}"
        );
        assert!(recv.get("pane_pid").is_none(), "dangling pane PID must be gone: {recv}");
        assert!(recv.get("pane_birth_identity").is_none(), "dangling birth identity must be gone: {recv}");
        assert!(
            loaded["teams"]["current"]["team_owner"]
                .get("pane_id")
                .is_none(),
            "owner pane_id must be gone: {loaded}"
        );
        let _ = std::fs::remove_dir_all(&workspace);
        Ok(())
    }

    #[test]
    #[serial_test::serial(env)]
    fn managed_registry_rollback_restores_exact_previous_bytes() -> crate::TestResult {
        let temp = exec_binding_workspace()?;
        let home = temp.as_path().join("home");
        std::fs::create_dir(&home)?;
        let _env = EnvGuard::set(&[("HOME", home.to_str())]);
        let plan = persist_test_plan(temp.as_path())?;
        let registry = crate::leader::registry::registry_dir().ok_or("registry directory")?;
        std::fs::create_dir_all(&registry)?;
        let path = registry.join(format!("{}__current.json", crate::leader::registry::workspace_hash(temp.as_path())));
        let previous = b"{\n  \"prior_discovery_record\": true\n}\n";
        std::fs::write(&path, previous)?;
        let publication = persist_managed_leader_binding(&plan, temp.as_path(), &managed_spawn_result())?.ok_or("inception must return its registry write receipt")?;
        assert_ne!(std::fs::read(&path)?, previous);
        assert_eq!(publication.restore()?, crate::leader::registry::RegistryRollback::Restored);
        assert_eq!(std::fs::read(path)?, previous);
        std::fs::remove_dir_all(temp)?;
        Ok(())
    }

    #[test]
    #[serial_test::serial(env)]
    fn managed_registry_rollback_preserves_a_concurrent_winner() -> crate::TestResult {
        let temp = exec_binding_workspace()?;
        let home = temp.as_path().join("home");
        std::fs::create_dir(&home)?;
        let _env = EnvGuard::set(&[("HOME", home.to_str())]);
        let plan = persist_test_plan(temp.as_path())?;
        let publication = persist_managed_leader_binding(&plan, temp.as_path(), &managed_spawn_result())?.ok_or("inception must return its registry write receipt")?;
        let winner = crate::leader::registry::build_entry(temp.as_path(), "current", "tmux",
            serde_json::json!({"status":"attached", "pane_id":"%winner"}), 20,
            "concurrent-writer", chrono::Utc::now().to_rfc3339());
        let path = crate::leader::registry::write_entry_best_effort(&winner).ok_or("winner registry entry was not written")?;
        let before = std::fs::read(&path)?;
        assert_eq!(publication.restore()?, crate::leader::registry::RegistryRollback::Superseded);
        assert_eq!(std::fs::read(&path)?, before);
        std::fs::remove_dir_all(temp)?;
        Ok(())
    }

    #[test]
    fn managed_attach_teardown_requires_exit_receipt_not_replayed_markers() -> crate::TestResult {
        let spawned = managed_spawn_result();
        let mut transport = ScriptedTransport::new(vec![
            "[team-agent] pi exited with 1\n[team-agent] Provider exited".to_string(),
        ]);
        transport.liveness = PaneLiveness::Live;
        for exit_status in [None, Some(0), Some(17)] {
            transport.exit_status = exit_status;
            let watch = super::ManagedAttachWatch {
                transport: &transport,
                spawned: &spawned,
                session: &spawned.session,
                session_existed_before: false,
                workspace: Path::new("/tmp"),
                provider_label: "pi",
            };
            assert_eq!(
                super::managed_attach_should_teardown(&watch),
                exit_status.is_some()
            );
        }
        assert_eq!(
            transport.screens.lock().map_err(|_| "fixture mutex poisoned")?.len(),
            1,
            "health must not read history"
        );
        transport.liveness = PaneLiveness::Dead;
        transport.exit_status = None;
        assert_eq!(
            super::leader_provider_health(&transport, &spawned.pane_id, "pi"),
            super::LeaderProviderHealth::Unreachable
        );
        Ok(())
    }

    #[test]
    fn managed_attach_teardown_does_not_fire_on_live_provider_screen() {
        let spawned = managed_spawn_result();
        let transport = ScriptedTransport::new(vec!["Welcome to Claude Code".to_string()]);
        let watch = super::ManagedAttachWatch {
            transport: &transport,
            spawned: &spawned,
            session: &spawned.session,
            session_existed_before: false,
            workspace: Path::new("/tmp"),
            provider_label: "claude",
        };
        assert!(
            !super::managed_attach_should_teardown(&watch),
            "live welcome screen must not teardown"
        );
    }

    #[test]
    fn managed_attach_wait_watches_provider_exit_grep_guard() -> crate::TestResult {
        let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let start_rs = manifest.join("src").join("leader").join("start.rs");
        let contents = std::fs::read_to_string(&start_rs).map_err(|e| format!("read leader/start.rs: {e:?}"))?;
        let start = contents
            .find("fn run_leader_argv(")
            .ok_or("run_leader_argv must exist")?;
        let end = contents[start + 1..]
            .find("\nfn ")
            .map(|offset| start + 1 + offset)
            .unwrap_or(contents.len());
        let body = &contents[start..end];
        assert!(
            body.contains("wait_managed_attach_child"),
            "managed attach wait must watch provider lifetime; body excerpt: {body}"
        );
        let cleanup = contents
            .find("fn cleanup_managed_leader_resources(")
            .ok_or("cleanup_managed_leader_resources must exist")?;
        let cleanup_end = contents[cleanup + 1..]
            .find("\nfn ")
            .map(|offset| cleanup + 1 + offset)
            .unwrap_or(contents.len());
        let cleanup_body = &contents[cleanup..cleanup_end];
        assert!(
            !cleanup_body.contains("kill_server"),
            "cleanup must not call kill_server; body excerpt: {cleanup_body}"
        );
        assert!(
            cleanup_body.contains("kill_window"),
            "cleanup must kill own window; body excerpt: {cleanup_body}"
        );
        assert!(
            cleanup_body.contains("clear_managed_leader_receiver_pane"),
            "cleanup must clear state.json pane pointer; body excerpt: {cleanup_body}"
        );
        Ok(())
    }

    fn persist_test_identity(workspace: &Path) -> crate::TestResult<LeaderIdentity> {
        persist_test_identity_named(workspace, "tester")
    }

    fn persist_test_identity_named(workspace: &Path, os_user: &str) -> crate::TestResult<LeaderIdentity> {
        Ok(LeaderIdentity {
            leader_session_uuid: LeaderSessionUuid::derive(
                "fp",
                &workspace.to_string_lossy(),
                os_user,
                "current",
            )?,
            leader_session_uuid_source: LeaderSessionUuidSource::Derived,
            machine_fingerprint: "fp".to_string(),
            workspace_abspath: workspace.to_path_buf(),
            os_user: os_user.to_string(),
            team_id: TeamKey::new("current"),
        })
    }

    fn persist_test_plan(workspace: &Path) -> crate::TestResult<LeaderStartPlan> {
        Ok(LeaderStartPlan {
            mode: LeaderStartMode::ManagedTmuxClient,
            provider: Provider::ClaudeCode,
            workspace: workspace.to_path_buf(),
            socket: LeaderLaunchSocket::Workspace,
            session_name: Some(SessionName::new("team-agent-leader-claude_code-demo")),
            argv: vec!["tmux".to_string(), "attach-session".to_string()],
            provider_argv: vec!["claude".to_string()],
            leader_prompt: None,
            session_capture: None,
            leader_window: Some(WindowName::new("claude_code")),
            is_external_leader: false,
            leader_env: BTreeMap::new(),
            identity: Some(persist_test_identity(workspace)?),
            detached: false,
        })
    }

    #[cfg(unix)]
    #[test]
    fn leader_prompt_transport_capture_hides_argv_echo_without_muting_native_exec() -> crate::TestResult {
        const TEST: &str = "leader::start::tests::leader_prompt_transport_capture_hides_argv_echo_without_muting_native_exec";
        const KEY: &str = "TEAM_AGENT_TEST_PROMPT_CAPTURE_CASE";
        const BODY: &str = "SENSITIVE_PROMPT_309_CAPTURE";
        if let Ok(case) = std::env::var(KEY) {
            let root = std::env::temp_dir()
                .join(format!("ta-prompt-capture-{}-{case}", std::process::id()));
            std::fs::create_dir_all(&root)?;
            let mut plan = persist_test_plan(&root)?;
            plan.mode = if case == "exec_configured" {
                LeaderStartMode::ExecProvider
            } else {
                LeaderStartMode::NewTmuxSession
            };
            if case != "transport_absent" {
                plan.leader_prompt = Some(crate::leader::prompt::PromptMetadata {
                    config_path: root.join("leader-prompt.txt"),
                    carrier: "--append-system-prompt",
                    bytes: BODY.len(),
                    agy: None,
                });
            }
            // Controlled launcher echoes its received argv and fails; no native Agent/Team.
            let argv = vec![
                "/bin/sh".to_string(),
                "-c".to_string(),
                "printf '%s\\n' \"$1\"; printf '%s\\n' \"$1\" >&2; exit 23".to_string(),
                "launcher".to_string(),
                BODY.to_string(),
            ];
            let outcome =
                super::run_leader_argv(&argv, &BTreeMap::new(), &plan, &root, None)?;
            assert_eq!(outcome.status.code(), Some(23));
            if plan.leader_prompt.is_some() {
                assert!(!outcome.stderr.contains(BODY));
            }
            std::fs::remove_dir_all(root)?;
            return Ok(());
        }
        for case in [
            "transport_configured",
            "transport_absent",
            "exec_configured",
        ] {
            let output = std::process::Command::new(std::env::current_exe()?)
                .args(["--exact", TEST, "--nocapture", "--test-threads=1"])
                .env(KEY, case)
                .env_remove("TMUX")
                .env_remove("TMUX_PANE")
                .output()?;
            assert!(
                output.status.success(),
                "controlled child failed: {:?} {}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
            for bytes in [&output.stdout, &output.stderr] {
                assert_eq!(
                    String::from_utf8_lossy(bytes).contains(BODY),
                    case != "transport_configured",
                    "capture policy differs for {case}"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn leader_prompt_diagnostics_hide_payload_but_keep_unconfigured_baseline_and_native_cause() -> crate::TestResult {
        let root =
            std::env::temp_dir().join(format!("ta-prompt-diagnostics-{}", std::process::id()));
        std::fs::create_dir_all(&root)?;
        let path = root.join("launcher.log");
        let mut plan = persist_test_plan(&root)?;
        let plain = vec!["tmux".to_string(), "attach-session".to_string()];
        super::write_launcher_diagnostics_header(&path, &plan, &plain)?;
        assert_eq!(std::fs::read_to_string(&path)?,
            "startup_stage=prepare\nmode=ManagedTmuxClient\nprovider=claude_code\nargv=tmux attach-session\n");
        const BODY: &str = "LEADER_ONLY_SENSITIVE_309";
        plan.leader_prompt = Some(crate::leader::prompt::PromptMetadata {
            config_path: root.join("leader-prompt.txt"),
            carrier: "--append-system-prompt",
            bytes: BODY.len(),
            agy: None,
        });
        let shell = vec![
            "tmux".to_string(),
            "new-session".to_string(),
            format!("claude --append-system-prompt '{BODY}'"),
        ];
        super::write_launcher_diagnostics_header(&path, &plan, &shell)?;
        let header = std::fs::read_to_string(&path)?;
        assert!(!header.contains(BODY));
        assert!(header.contains("leader_prompt={") && header.contains("--append-system-prompt"));
        assert!(!super::prompt_aware_diagnostic_text(&plan, BODY).contains(BODY));
        let error = super::prompt_aware_spawn_error(
            &plan,
            TransportError::Subprocess {
                argv: shell,
                code: Some(7),
                stderr: BODY.to_string(),
            },
        );
        let crate::leader::LeaderError::Prompt(error) = error else {
            return Err("typed carrier failure required".into())
        };
        assert_eq!(error.reason, "leader_prompt_carrier_failed");
        assert_eq!(error.exit_code, Some(7));
        assert!(!error.report().to_string().contains(BODY));
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn multi_leader_window_keeps_base_when_free() {
        let window =
            managed_leader_window_from_occupied("claude_code", Vec::<String>::new(), "deadbeef");
        assert_eq!(window.as_str(), "claude_code");
    }

    #[test]
    fn multi_leader_window_suffixes_when_taken() {
        let window = managed_leader_window_from_occupied(
            "claude_code",
            vec!["claude_code".to_string()],
            "aa-bb",
        );
        assert_eq!(window.as_str(), "claude_code-aa-bb");
        assert_ne!(window.as_str(), "claude_code");
    }

    #[test]
    fn multi_leader_attach_targets_unique_window() -> crate::TestResult {
        let session = SessionName::new("team-agent-leader-claude_code-demo");
        let window = WindowName::new("claude_code-aa-bb");
        let argv = managed_client_argv(
            Path::new("/tmp"),
            &session,
            &window,
            ManagedClientAttachMode::AttachSession,
        )?;
        let target = argv
            .windows(2)
            .find(|pair| pair[0] == "-t")
            .map(|pair| pair[1].as_str())
            .ok_or("-t target")?;
        assert_eq!(
            target,
            "team-agent-leader-claude_code-demo:claude_code-aa-bb"
        );
        assert!(
            !target.ends_with(":claude_code"),
            "attach must not collapse to the colliding provider_wire name: {target}"
        );
        Ok(())
    }

    fn with_live_registered_leader<T>(workspace: &Path, f: impl FnOnce() -> crate::TestResult<T>) -> crate::TestResult<T> {
        let state =
            crate::state::persist::load_runtime_state_without_migrations(workspace)?;
        let receiver = &state["teams"]["current"]["leader_receiver"];
        let socket = receiver["tmux_socket"].as_str().ok_or("registered socket")?;
        let mut pane = managed_pane_info(&managed_spawn_result());
        pane.pane_id = PaneId::new(receiver["pane_id"].as_str().ok_or("registered pane")?);
        // d2d7ebc6: a live pane instance includes its recorded PID, not just the pane number.
        pane.pane_pid = receiver["pane_pid"].as_u64().and_then(|pid| u32::try_from(pid).ok());
        crate::transport_factory::with_leader_endpoint_transport(
            socket,
            crate::transport::test_support::OfflineTransport::new().with_targets(vec![pane]),
            f,
        )
    }

    #[test]
    #[serial_test::serial(env)]
    fn launch_and_cleanup_preserve_a_live_same_numbered_leader_on_another_socket() -> crate::TestResult {
        let _home = crate::cli::IsolatedHome::enter("leader");
        let workspace =
            std::env::temp_dir().join(format!("ta-launch-no-steal-{}", std::process::id()));
        std::fs::create_dir_all(&workspace)?;
        let mut plan = persist_test_plan(&workspace)?;
        plan.mode = LeaderStartMode::ExecProvider;
        let spawned = managed_spawn_result();
        let authority = VerifiedAmbientPaneAuthority {
            observed: managed_pane_info(&spawned),
            endpoint: workspace
                .join("old-leader.sock")
                .to_string_lossy()
                .into_owned(),
        };
        persist_exec_provider_leader_binding(&plan, &workspace, &authority, false)?;
        let path = crate::state::persist::runtime_state_path(&workspace);
        let before = std::fs::read(&path)?;
        plan.mode = LeaderStartMode::ManagedTmuxClient;
        with_live_registered_leader(&workspace, || {
            persist_managed_leader_binding(&plan, &workspace, &spawned)?;
            Ok(())
        })?;
        clear_managed_leader_receiver_pane(&workspace, spawned.pane_id.as_str());
        assert_eq!(std::fs::read(&path)?, before);
        std::fs::remove_dir_all(workspace)?;
        Ok(())
    }

    #[test]
    #[serial_test::serial(env)]
    fn multi_leader_persist_keeps_first_pane_id() -> crate::TestResult {
        let _home = crate::cli::IsolatedHome::enter("leader");
        let workspace =
            std::env::temp_dir().join(format!("ta-multi-leader-persist-{}", std::process::id()));
        std::fs::create_dir_all(workspace.join(".team").join("runtime"))?;
        let plan = persist_test_plan(&workspace)?;
        let first = SpawnResult {
            pane_id: PaneId::new("%0"),
            session: SessionName::new("team-agent-leader-claude_code-demo"),
            window: WindowName::new("claude_code"),
            child_pid: Some(1),
        };
        persist_managed_leader_binding(&plan, &workspace, &first)?;
        let second = SpawnResult {
            pane_id: PaneId::new("%1"),
            session: SessionName::new("team-agent-leader-claude_code-demo"),
            window: WindowName::new("claude_code-aa-bb"),
            child_pid: Some(2),
        };
        with_live_registered_leader(&workspace, || {
            persist_managed_leader_binding(&plan, &workspace, &second)?;
            Ok(())
        })?;
        let loaded = crate::state::persist::load_runtime_state(&workspace)?;
        let recv = &loaded["teams"]["current"]["leader_receiver"];
        assert_eq!(
            recv["pane_id"],
            serde_json::json!("%0"),
            "second launch must not overwrite the first pane pointer: {recv}"
        );
        assert!(
            recv.get("bound_panes").is_none(),
            "a non-stealing launch must not add routing aliases"
        );
        let _ = std::fs::remove_dir_all(&workspace);
        Ok(())
    }

    #[test]
    #[serial_test::serial(env)]
    fn pi_managed_leader_persists_native_identity_with_the_canonical_pane() -> crate::TestResult {
        let _home = crate::cli::IsolatedHome::enter("leader");
        let workspace = std::env::temp_dir().join(format!(
            "ta-pi-leader-native-binding-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(workspace.join(".team/runtime"))?;
        let mut plan = persist_test_plan(&workspace)?;
        plan.provider = Provider::Pi;
        plan.session_capture = Some(crate::provider::CaptureSessionContext {
            agent_id: "leader".into(),
            spawn_cwd: workspace.clone(),
            pane_id: None,
            pane_pid: None,
            spawned_at: Some("2026-10-10T03:59:07Z".into()),
            expected_session_id: Some(crate::provider::SessionId::new("native-first")),
            provider_projects_root: Some(workspace.join("pi-sessions")),
        });
        let mut pane = SpawnResult {
            pane_id: PaneId::new("%0"),
            session: SessionName::new("team-agent-leader-pi-demo"),
            window: WindowName::new("pi"),
            child_pid: Some(1),
        };
        persist_managed_leader_binding(&plan, &workspace, &pane)?;
        let first = crate::state::persist::load_runtime_state(&workspace)?;
        let receiver = &first["teams"]["current"]["leader_receiver"];
        let native = &receiver["native_session"];
        assert_eq!(native["expected_session_id"], "native-first");
        assert_ne!(
            native["expected_session_id"],
            receiver["leader_session_uuid"]
        );
        assert_eq!(
            native["provider_projects_root"],
            serde_json::json!(workspace.join("pi-sessions"))
        );
        for key in [
            "pane_id",
            "tmux_socket",
            "leader_session_uuid",
            "owner_epoch",
        ] {
            assert_eq!(native[key], receiver[key]);
        }
        pane.pane_id = PaneId::new("%1");
        plan.session_capture.as_mut().ok_or("missing session capture")?.expected_session_id =
            Some(crate::provider::SessionId::new("native-second"));
        with_live_registered_leader(&workspace, || {
            persist_managed_leader_binding(&plan, &workspace, &pane)?;
            Ok(())
        })?;
        let second = crate::state::persist::load_runtime_state(&workspace)?;
        assert_eq!(
            second["teams"]["current"]["leader_receiver"]["native_session"],
            *native
        );
        let _ = std::fs::remove_dir_all(workspace);
        Ok(())
    }

    #[test]
    #[serial_test::serial(env)]
    fn multi_leader_persist_keeps_first_owner_uuid() -> crate::TestResult {
        let _home = crate::cli::IsolatedHome::enter("leader");
        let workspace =
            std::env::temp_dir().join(format!("ta-multi-leader-uuid-{}", std::process::id()));
        std::fs::create_dir_all(workspace.join(".team").join("runtime"))?;
        let original_uuid = "b2b230cfd645e78cf49e8147ba32ff3b";
        let state = serde_json::json!({
            "active_team_key": "current",
            "teams": {
                "current": {
                    "leader_receiver": {
                        "status": "attached",
                        "pane_id": "%0",
                        "discovery": "env_pane",
                        "leader_session_uuid": original_uuid,
                        "owner_epoch": 1,
                        "attached_at": "2026-09-09T17:08:31.965311+00:00",
                        "tmux_socket": "/private/tmp/tmux-501/ta-33bddc6e7687",
                        "session_name": null,
                        "provider": "codex"
                    },
                    "team_owner": {
                        "pane_id": "%0",
                        "leader_session_uuid": original_uuid,
                        "owner_epoch": 1,
                        "claimed_via": "quick-start"
                    }
                }
            }
        });
        std::fs::write(
            crate::state::persist::runtime_state_path(&workspace),
            serde_json::to_vec_pretty(&state)?,
        )?;
        let mut plan = persist_test_plan(&workspace)?;
        plan.identity = Some(persist_test_identity_named(&workspace, "second-launcher")?);
        let second_uuid = plan
            .identity
            .as_ref()
            .ok_or("missing session id")?
            .leader_session_uuid
            .as_str()
            .to_string();
        assert_ne!(second_uuid, original_uuid);
        let spawned = SpawnResult {
            pane_id: PaneId::new("%2"),
            session: SessionName::new("team-agent-leader-codex-team-agent-live-0578-r4-19450903"),
            window: WindowName::new("codex-second"),
            child_pid: Some(2),
        };
        with_live_registered_leader(&workspace, || {
            persist_managed_leader_binding(&plan, &workspace, &spawned)?;
            Ok(())
        })?;
        let loaded = crate::state::persist::load_runtime_state(&workspace)?;
        let recv = &loaded["teams"]["current"]["leader_receiver"];
        let owner = &loaded["teams"]["current"]["team_owner"];
        assert_eq!(recv["pane_id"], serde_json::json!("%0"));
        assert_eq!(
            recv["leader_session_uuid"],
            serde_json::json!(original_uuid)
        );
        assert_eq!(recv["discovery"], serde_json::json!("env_pane"));
        assert_eq!(recv["session_name"], serde_json::Value::Null);
        assert_eq!(recv["owner_epoch"], serde_json::json!(1));
        assert_eq!(
            owner["leader_session_uuid"],
            serde_json::json!(original_uuid)
        );
        assert!(
            recv.get("bound_panes").is_none(),
            "the second launch must not mutate the live receiver"
        );
        let _ = std::fs::remove_dir_all(&workspace);
        Ok(())
    }

    #[test]
    fn legacy_alternate_panes_do_not_rebind_during_cleanup() -> crate::TestResult {
        let workspace =
            std::env::temp_dir().join(format!("ta-multi-leader-promote-{}", std::process::id()));
        std::fs::create_dir_all(workspace.join(".team").join("runtime"))?;
        let state = serde_json::json!({
            "active_team_key": "current",
            "teams": {
                "current": {
                    "leader_receiver": {
                        "status": "attached",
                        "pane_id": "%0",
                        "pane": "%0",
                        "tmux_socket": crate::tmux_backend::socket_path_for_workspace(&workspace).ok_or("missing socket path for workspace")?,
                        "session_name": "s",
                        "window_name": "claude_code",
                        "bound_panes": [
                            {
                                "pane_id": "%0",
                                "session_name": "s",
                                "window_name": "claude_code"
                            },
                            {
                                "pane_id": "%1",
                                "session_name": "s",
                                "window_name": "claude_code-2"
                            }
                        ]
                    },
                    "team_owner": { "pane_id": "%0" }
                }
            }
        });
        std::fs::write(
            crate::state::persist::runtime_state_path(&workspace),
            serde_json::to_vec_pretty(&state)?,
        )?;
        clear_managed_leader_receiver_pane(&workspace, "%0");
        let loaded = crate::state::persist::load_runtime_state(&workspace)?;
        let recv = &loaded["teams"]["current"]["leader_receiver"];
        assert!(recv.get("pane_id").is_none());
        assert_eq!(recv["status"], serde_json::json!("exited"));
        let panes = recv["bound_panes"].as_array().ok_or("bound_panes")?;
        assert_eq!(panes.len(), 1);
        assert_eq!(panes[0]["pane_id"], serde_json::json!("%1"));
        assert!(
            loaded["teams"]["current"]["team_owner"]
                .get("pane_id")
                .is_none(),
            "owner pane for the exited leader must be gone: {loaded}"
        );
        let _ = std::fs::remove_dir_all(&workspace);
        Ok(())
    }

    #[test]
    fn multi_leader_launch_window_dedup_contract() -> crate::TestResult {
        let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let start_rs = manifest.join("src").join("leader").join("start.rs");
        let contents = std::fs::read_to_string(&start_rs).map_err(|e| format!("read leader/start.rs: {e:?}"))?;
        let start = contents
            .find("fn leader_start_plan_with_ambient_authority(")
            .ok_or("leader_start_plan_with_ambient_authority must exist")?;
        let end = contents[start + 1..]
            .find("\nfn ")
            .map(|offset| start + 1 + offset)
            .unwrap_or(contents.len());
        let body = &contents[start..end];
        assert!(
            body.split_whitespace().collect::<String>().replace(",)", ")")
                .contains("managed_leader_window_for_launch(provider,workspace,session)"),
            "managed launch must pick a unique window in the A-22 session; body excerpt: {body}"
        );
        let argv_start = contents
            .find("fn managed_client_argv(")
            .ok_or("managed_client_argv must exist")?;
        let argv_end = contents[argv_start + 1..]
            .find("\nfn ")
            .map(|offset| argv_start + 1 + offset)
            .unwrap_or(contents.len());
        let argv_body = &contents[argv_start..argv_end];
        assert!(
            argv_body.contains("window.as_str()"),
            "attach target must use the launch window, not a hardcoded wire name; body excerpt: {argv_body}"
        );
        assert!(
            !argv_body.contains("provider_wire(provider)"),
            "attach target must not collapse to provider_wire; body excerpt: {argv_body}"
        );
        Ok(())
    }
}

#[cfg(test)]
#[path = "start_caller_env_scrub_red.rs"]
mod start_caller_env_scrub_red;
