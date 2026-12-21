//! Codex CLI contract leaf, canonical key `codex_tui`. It is the only Codex
//! worker runtime: a role declaring `codex`, `codex_cli` or `codex-cli`
//! selects it. The `team-agent codex` leader and app-server keep their own path.
//! Measured recipes do not themselves constitute Team G1–G5 acceptance.
pub mod catalog;
pub mod descriptor;
pub mod interaction;
pub mod launcher;
pub use descriptor::{CODEX_DESCRIPTOR, APP_SERVER_DESCRIPTOR, APP_SERVER, ID, UNVERIFIED};
use std::{collections::{BTreeMap, BTreeSet}, ffi::OsString, path::PathBuf};
use crate::contract::{descriptor::*, fork::*, hooks::*, plan::*, types::*};

// Never derive Debug: argv/env/prompt values are not diagnostic payloads.
pub struct McpStdio { pub executable: PathBuf, pub arguments: Vec<String>, pub environment: BTreeMap<String, String> }
pub struct CodexAdapter { mcp: McpStdio, runtime: Option<launcher::RuntimeInstallation> }
/// JSON basic string escaping is a TOML basic-string subset for these bounded
/// strings. Reject controls whose JSON escapes are not TOML escapes.
fn toml_string(value: &str) -> Result<String, ContractError> {
    if value.chars().any(|ch| ch.is_control() && !matches!(ch, '\n' | '\r' | '\t')) { return Err(ContractError::Invalid("Codex TOML control character")); }
    serde_json::to_string(value).map_err(|_| ContractError::Invalid("Codex TOML string"))
}
impl CodexAdapter {
    pub fn new(mcp: McpStdio) -> Result<Self, ContractError> {
        require_absolute(&mcp.executable, "Codex MCP executable")?;
        if mcp.executable.to_str().is_none() || mcp.arguments.iter().any(|arg| arg.contains('\0')) { return Err(ContractError::Invalid("Codex MCP arguments")); }
        EnvironmentDelta { remove: BTreeSet::new(), set: mcp.environment.iter().map(|(key, value)| (key.clone(), value.into())).collect() }.validate()?;
        Ok(Self { mcp, runtime: None })
    }
    pub fn with_runtime(mut self, runtime: launcher::RuntimeInstallation) -> Self { self.runtime = Some(runtime); self }
    pub fn hooks(&self) -> ProviderHooks<'_> {
        ProviderHooks {
            catalog: HookBinding::Bound(self),
            plan: HookBinding::Bound(self),
            materialize: HookBinding::NotRequired(Reason {
                code: "codex-argv-only",
                message: "Codex receives the prompt and MCP overrides through argv",
            }),
            session: HookBinding::Bound(self),
            semantic: HookBinding::Bound(self),
            interaction: HookBinding::Bound(self),
            fork: HookBinding::Bound(self),
        }
    }
    /// The owned stdio server as `-c` overrides for this invocation only. The
    /// owned tools never prompt; every other approval follows the bypass intent.
    /// They also stay in the initial tool list: for a catalog model with
    /// `supports_search_tool`, Codex otherwise defers every MCP tool behind its
    /// own `tool_search`, whose `limit: Option<usize>` rejects a model's `5.0`
    /// before any search runs, so the team tools are never found (#394).
    pub fn mcp_overrides(&self, _owner: &InstanceIdentity) -> Result<Vec<OsString>, ContractError> {
        let key = "team_orchestrator";
        let args = self.mcp.arguments.iter().map(|arg| toml_string(arg)).collect::<Result<Vec<_>, _>>()?.join(", ");
        let mut values = vec![
            format!("mcp_servers.{key}.command={}", toml_string(self.mcp.executable.to_str().ok_or(ContractError::Invalid("Codex MCP path UTF-8"))?)?),
            format!("mcp_servers.{key}.args=[{args}]"),
        ];
        if !self.mcp.environment.is_empty() {
            let env = self.mcp.environment.iter().map(|(key, value)| Ok(format!("{} = {}", toml_string(key)?, toml_string(value)?))).collect::<Result<Vec<_>, ContractError>>()?;
            values.push(format!("mcp_servers.{key}.env={{ {} }}", env.join(", ")));
        }
        values.extend([format!("mcp_servers.{key}.tool_timeout_sec=600.0"), format!("mcp_servers.{key}.default_tools_approval_mode=\"approve\""),
            format!("mcp_servers.{key}.omit_tools_from=[\"deferred\"]")]);
        Ok(values.into_iter().flat_map(|value| [OsString::from("-c"), value.into()]).collect())
    }
}
fn failure(error: ContractError, resources: Vec<OwnedResourceReceipt>) -> PartialFailure { PartialFailure { error, receipt: MaterializeReceipt { resources } } }
/// Stable, generation-specific namespace. A collision cannot substitute a
/// helper: the root still requires this exact instance's owned-process T3a and
/// same live connection call/write evidence before allowing ordinary input.
pub fn server_key(owner: &InstanceIdentity) -> String {
    let text = format!("codex-team-v1\0{}\0{}\0{}\0{}", owner.scope.as_str(), owner.seat.as_str(), owner.instance.as_str(), owner.generation.0);
    format!("team_{}", &crate::host::digest_hex(crate::host::digest(text.as_bytes()))[..32])
}
fn session_uuid(id: &str) -> bool {
    id.len() == 36 && id.bytes().enumerate().all(|(i, byte)| if [8, 13, 18, 23].contains(&i) { byte == b'-' } else { byte.is_ascii_hexdigit() })
}
fn profile(provider: &str) -> &'static crate::contract::delivery::InputProfile {
    if provider == APP_SERVER {
        &interaction::APP_PROFILES[0]
    } else {
        &interaction::PROFILES[0]
    }
}
impl PlanHook for CodexAdapter {
    fn plan(&self, resolved: &ResolvedLaunch) -> Result<LaunchPlan, ContractError> {
        let r = resolved.request();
        let runtime = self.runtime.as_ref().ok_or(ContractError::Unverified { field: "Codex runtime installation", reason: UNVERIFIED })?;
        let structured=resolved.provider().as_str()==APP_SERVER;
        if (!structured && resolved.provider().as_str() != ID) || r.native != runtime.native || r.paths.executable != runtime.engine
            || r.paths.launcher != runtime.launcher()
            || !profile(&r.provider).matches_native(&r.native) || r.channel != profile(&r.provider).channel || r.mode != LaunchMode::FullWorker
            || r.auth != AuthMode::NativeSubscription || self.mcp.executable != r.paths.candidate
            || !matches!(r.operation, Operation::Fresh | Operation::Resume | Operation::NativeNewSeat)
        { return Err(ContractError::Mismatch("Codex native launch identity")); }
        let instructions = r.prompt.as_ref().ok_or(ContractError::Invalid("Codex worker prompt"))?;
        // `codex fork <uuid>` resolves the parent thread by ID from any cwd and
        // starts a new thread (`forked_from_id`) in this seat's own cwd.
        let session = match resolved.expected_session() {
            ExpectedSession::CaptureAfterLaunch => None,
            ExpectedSession::Resume(binding) if session_uuid(binding.native_session.as_str()) => Some(("resume", binding.native_session.as_str())),
            ExpectedSession::CaptureAfterNativeFork { parent } if !structured && session_uuid(parent.as_str()) => Some(("fork", parent.as_str())),
            _ => return Err(ContractError::Invalid("Codex fresh/current, exact resume or native fork only")),
        };
        // The update modal is disabled for this invocation; --no-daemon keeps
        // the engine in the owned pane.
        let mut arguments: Vec<OsString> = session.map(|(subcommand, _)| OsString::from(subcommand)).into_iter().collect();
        arguments.extend(["--no-alt-screen".into(), "--no-daemon".into(), "-c".into(), "check_for_update_on_startup=false".into(),
            "-c".into(), "tui.status_line=[\"session-id\"]".into()]);
        // A verified ResumeBinding owns the launch CWD, including a relocated
        // authority workspace. Never reopen the obsolete cwd saved in the native
        // thread or persist an "Always" preference in the user's configuration.
        if r.operation == Operation::Resume {
            arguments.extend(["-c".into(), "tui.resume_cwd=\"current\"".into()]);
        }
        if structured {
            arguments = vec!["app-server".into()];
        }
        let model = arguments.len();
        let exact = resolved
            .model()
            .ok_or(ContractError::Invalid("Codex exact model"))?;
        if structured {
            arguments.extend(["-c".into(), format!("model={}", toml_string(exact)?).into()]);
        } else {
            arguments.extend(["--model".into(), exact.into()]);
        }
        let prompt = arguments.len();
        arguments.extend([
            "-c".into(),
            format!("developer_instructions={}", toml_string(instructions)?).into(),
        ]);
        let start = arguments.len();
        arguments.extend(self.mcp_overrides(&r.identity)?);
        let mcp = CarrierUse::Specified(CarrierRef::Arguments((start..arguments.len()).collect()));
        // Native shell tools must retain the host-minted worker/caller tuple.
        arguments.extend(["-c".into(), "shell_environment_policy.inherit=\"all\"".into()]);
        // The leader authorizes this exact worker CWD. Grant folder trust only
        // for this invocation, without changing approval/sandbox intent or the
        // user's on-disk project trust map. An inline table preserves dotted paths.
        let cwd = toml_string(r.paths.cwd.path.to_str().ok_or(ContractError::Invalid("Codex workspace UTF-8"))?)?;
        arguments.extend(["-c".into(), format!("projects={{{cwd}={{trust_level=\"trusted\"}}}}").into()]);
        // The native sandbox applies to the actual project CWD; approvals retain
        // the existing user policy when bypass is not requested.
        let bypass=if structured{
            let index=arguments.len();
            if r.bypass {
                arguments.extend(["-c".into(),"approval_policy=\"never\"".into(),"-c".into(),"sandbox_mode=\"danger-full-access\"".into()]);
                CarrierUse::Specified(CarrierRef::Arguments((index..arguments.len()).collect()))
            }else{
                arguments.extend(["-c".into(),"sandbox_mode=\"workspace-write\"".into()]);
                CarrierUse::NotRequested
            }
        } else if r.bypass { let index = arguments.len(); arguments.push("--dangerously-bypass-approvals-and-sandbox".into()); CarrierUse::Specified(CarrierRef::Arguments(vec![index])) }
            else { arguments.extend(["--sandbox".into(), "workspace-write".into()]); CarrierUse::NotRequested };
        let effort = match resolved.effort() {
            EffortResolution::Unspecified => CarrierUse::NotRequested,
            EffortResolution::Pass(effort) => { let index = arguments.len(); arguments.extend(["-c".into(), format!("model_reasoning_effort={}", effort.as_str()).into()]); CarrierUse::Specified(CarrierRef::Arguments(vec![index, index + 1])) },
            EffortResolution::Ignored { reason, .. } => return Err(ContractError::EffortRejected(*reason)),
        };
        if !structured {
            arguments.extend(session.map(|(_, id)| OsString::from(id)));
        }
        // The pane execs bare `codex` through PATH, so the user's wrapper runs and
        // keeps the name. The engine is only the image that route must exec into.
        Ok(LaunchPlan { executable: runtime.engine.clone(), launcher: r.paths.launcher.clone(), arguments, executable_inputs: vec![], cwd: r.paths.cwd.path.clone(),
            environment: EnvironmentDelta { remove: BTreeSet::from(["OPENAI_API_KEY".into(), "CODEX_API_KEY".into()]),
                set: BTreeMap::from([("HOME".into(), runtime.home().as_os_str().to_owned())]) },
            expected_session: resolved.expected_session().clone(),
            carriers: CarrierReport {
                model: CarrierUse::Specified(CarrierRef::Arguments(vec![model, model + 1])),
                prompt: CarrierUse::Specified(CarrierRef::Arguments(vec![prompt, prompt + 1])),
                mcp,
                bypass,
                effort,
            },
            materialization: vec![],
        })
    }
}
impl CatalogHook for CodexAdapter {
    fn discover(&self, request: &CatalogRequest, host: &mut dyn BoundedReadHost) -> Result<CatalogObservation, ReadFailure> {
        catalog::validate_catalog_request(request).map_err(ReadFailure::Error)?;
        let output = host.read_catalog(request)?;
        if output.elapsed > request.bounds.deadline { return Err(ReadFailure::TimedOut { elapsed: output.elapsed }); }
        if output.stdout.len() > request.bounds.max_output_bytes { return Err(ReadFailure::OutputLimit { limit: request.bounds.max_output_bytes }); }
        if output.exit_code != 0 { return Err(ReadFailure::Exit { code: output.exit_code }); }
        Ok(CatalogObservation { provider: request.provider.clone(), native: request.native.clone(), schema: request.source.schema.into(), models: catalog::parse_catalog(&output.stdout).map_err(ReadFailure::Error)? })
    }
}
/// Codex's own `codex fork <uuid>` creates the child thread; nothing is staged.
impl ForkHook for CodexAdapter {
    fn stage(&self, request: &ResolvedFork, _io: &mut dyn OwnedIo) -> Result<NativeForkPlan, PartialFailure> {
        native_new_seat_stage(request).map_err(|error| failure(error, vec![]))
    }
}
