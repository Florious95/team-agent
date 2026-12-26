//! Grok ACP worker. The PATH entry launches the agent; only the session reply
//! can confirm which model is running.
use super::{
    unverified, Installation, Invocation, Launch, ModelVerification, Session, StructuredLeaf,
};
use crate::{
    contract::{
        delivery::{InputProfile, ProfileIdentity},
        descriptor::*,
        hooks::ReadBounds,
        plan::{CatalogObservation, EnvironmentDelta},
        types::{Support::Supported, *},
    },
    host::{
        command::{CommandRequest, CommandRunner, OutputLimits, PublicCommand, RealCommandRunner},
        process::fingerprint_file,
    },
    structured::{acp, Dialect},
};
use serde_json::json;
use std::{
    path::Path,
    time::{Duration, Instant},
};

pub const ID: &str = "grok_acp";
const COMMAND: &str = "grok";
const SERVER: &str = "team_orchestrator";
const EFFORT: &str = "--reasoning-effort";
const BYPASS: &str = "--always-approve";
const SOURCE: CatalogSource = CatalogSource {
    arguments: &["--version"],
    schema: "grok-acp-version-v1",
};
const PROFILE: InputProfile = InputProfile {
    id: "grok-acp-v1",
    identity: ProfileIdentity::RuntimeCaptured,
    harness: COMMAND,
    ui: "acp",
    platform: if cfg!(target_os = "macos") {
        Platform::MacOs
    } else if cfg!(target_os = "linux") {
        Platform::Linux
    } else {
        Platform::Windows
    },
    channel: Channel::Acp,
    // SHA-256 of grok-acp-v1:stdio;team_orchestrator;single-flight;_x.ai/queue/changed:/runningPromptId
    policy_sha256: Digest([
        196, 107, 175, 8, 81, 212, 185, 130, 73, 85, 71, 218, 142, 159, 202, 121, 8, 154, 254, 5,
        4, 43, 220, 89, 125, 39, 165, 247, 95, 201, 247, 15,
    ]),
    operations: &[
        Operation::FirstBusiness,
        Operation::OrdinarySend,
        Operation::SessionInspect,
        Operation::Stop,
    ],
    policy: Support::Unsupported(Reason {
        code: "structured-no-keys",
        message: "Grok ACP accepts only session prompts",
    }),
};

pub static LEAF: StructuredLeaf = {
    let mut leaf = unverified(ID, COMMAND, "Grok ACP launch not configured");
    let d = &mut leaf.descriptor;
    d.identity.display_name = "Grok ACP";
    d.model.selection = Supported(ModelSelection::NativeDefaultOrOpaqueId);
    d.model.catalog = Supported(SOURCE);
    d.auth.subscription = Supported(AuthMechanism::NativeExistingSession);
    d.effort.admission = [const { EffortAdmission::Pass }; 6];
    // The relay consumes the plan's private session argument before exec.
    // Prompt and tools stay in ACP; effort also becomes a native flag.
    d.effort.carrier = Supported(ValueCarrier::ConfigArgument {
        flag: EFFORT,
        key: "effort",
    });
    d.bypass.intent = Supported(BypassPolicy {
        enabled_arguments: &[BYPASS],
        requires_startup_consent: false,
    });
    d.prompt.carrier = Supported(PromptCarrier::Argv);
    d.mcp.carrier = Supported(McpCarrier::Argv);
    d.mcp.isolation = McpIsolation::OwnedServerIsolated;
    // The name is stable inside ACP; each session supplies its own server
    // command and generation binding, not a global MCP configuration.
    d.tool_names.naming = Supported(ToolNaming::RuntimeBound);
    d.session.resume = Supported(ResumeMode::ExactId);
    d.input.profiles = Supported(&[PROFILE]);
    d.probe_sources.process = Supported(ProbeSource::Host);
    d.probe_sources.pane = Supported(ProbeSource::Host);
    d.probe_sources.server = Supported(ProbeSource::ServerLifecycle);
    d.probe_sources.client_binding = Supported(ProbeSource::NativeRuntime);
    d.probe_sources.round_trip = Supported(ProbeSource::NativeRuntime);
    leaf.launch = Supported(Launch {
        discover,
        server_key: |_| SERVER.into(),
        invocation,
        dialect,
        accept_model: |requested, observed| match observed {
            Some(id) if nonblank(id) && id == requested => Ok(ModelVerification::Verified),
            Some(_) => Err("Grok ACP model mismatch".into()),
            None => Err("Grok ACP session omitted the current model".into()),
        },
        eof_grace: Duration::from_secs(2),
    });
    leaf
};

fn environment() -> EnvironmentDelta {
    EnvironmentDelta {
        remove: ["XAI_API_KEY".into(), "GROK_API_KEY".into()].into(),
        set: [("GROK_DISABLE_AUTOUPDATER".into(), "1".into())].into(),
    }
}

fn version(bytes: &[u8]) -> Result<String, ContractError> {
    let invalid = ContractError::Invalid("Grok version: expected grok major.minor.patch");
    let Some(value) = std::str::from_utf8(bytes)
        .ok()
        .and_then(|s| s.trim_end().strip_prefix("grok "))
    else {
        return Err(invalid);
    };
    let release = value.split_once(' ').map_or(value, |(release, _)| release);
    let mut parts = release.split('.');
    if value.chars().any(char::is_control)
        || parts.clone().count() != 3
        || parts.any(|s| s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()))
    {
        return Err(invalid);
    }
    Ok(value.into())
}

fn discover(
    command: &PublicCommand,
    cwd: &Path,
    bounds: ReadBounds,
) -> Result<Installation, ContractError> {
    bounds.validate()?;
    if command.name != COMMAND {
        return Err(ContractError::Mismatch("Grok public command"));
    }
    let started = Instant::now();
    let remaining = || bounds.deadline.saturating_sub(started.elapsed());
    // Fence the PATH wrapper and its final native image around the probe.
    // The latter is evidence only, never an alternative command to run.
    let capture = || {
        let engine = command
            .native_image()
            .map_err(|_| ContractError::Invalid("Grok native image on PATH"))?;
        let fingerprint = |path: &Path| {
            fingerprint_file(path, 1024 * 1024 * 1024, remaining())
                .map_err(|_| ContractError::Invalid("Grok executable fingerprint"))
        };
        let image = fingerprint(&engine)?;
        let entry = if command.entry == engine {
            image
        } else {
            fingerprint(&command.entry)?
        };
        Ok::<_, ContractError>((engine, image, entry))
    };
    let before = capture()?;
    let mut env = environment();
    env.set.insert("PATH".into(), command.search_path.clone());
    let reply = RealCommandRunner::default().run(&CommandRequest {
        executable: command.entry.clone(),
        arguments: SOURCE.arguments.iter().map(|s| (*s).into()).collect(),
        cwd: Some(cwd.into()),
        environment: env,
        stdin: None,
        budget: remaining(),
        limits: OutputLimits {
            stdout: bounds.max_output_bytes,
            stderr: bounds.max_output_bytes,
            stdin: 0,
        },
        reject_stdout: None,
    });
    if !reply.success() {
        return Err(ContractError::Invalid("Grok --version command failed"));
    }
    let version = version(&reply.stdout)?;
    if capture()? != before {
        return Err(ContractError::Mismatch("Grok changed during discovery"));
    }
    let (engine, executable_sha256, entry) = before;
    Ok(Installation {
        launcher: command.launch_entrypoint(entry),
        engine,
        catalog: CatalogObservation {
            provider: ProviderId::new(ID)?,
            schema: SOURCE.schema.into(),
            models: vec![],
            native: NativeIdentity {
                version,
                harness: PROFILE.harness.into(),
                ui: PROFILE.ui.into(),
                platform: PROFILE.platform,
                executable_sha256,
            },
        },
    })
}

fn invocation(session: &Session) -> Result<Invocation, ContractError> {
    if !nonblank(&session.model) {
        return Err(ContractError::Invalid(
            "Grok ACP requires an explicit model",
        ));
    }
    let mut arguments = Vec::new();
    if !session.bypass {
        arguments.extend([
            "--permission-mode".into(),
            "default".into(),
            "--allow".into(),
            format!("MCPTool({SERVER}__*)"),
        ]);
    }
    arguments.extend([
        "agent".into(),
        "--no-leader".into(),
        "-m".into(),
        session.model.clone(),
    ]);
    if let Some(effort) = &session.effort {
        arguments.extend([EFFORT.into(), effort.clone()]);
    }
    if session.bypass {
        arguments.push(BYPASS.into());
    }
    arguments.extend_from_slice(&session.arguments);
    arguments.push("stdio".into());
    Ok(Invocation {
        arguments,
        environment: environment(),
    })
}

fn dialect(session: &Session) -> Result<Box<dyn Dialect>, String> {
    let tools = &session.tools;
    let command = tools
        .executable
        .to_str()
        .ok_or("Grok ACP requires a UTF-8 MCP command")?;
    let env: Vec<_> = tools
        .environment
        .iter()
        .map(|(name, value)| json!({ "name": name, "value": value }))
        .collect();
    Ok(Box::new(acp::Acp::new(acp::Options {
        cwd: session.cwd.clone(),
        mcp_servers: vec![json!({
            "name": SERVER, "command": command, "args": tools.arguments, "env": env
        })],
        meta: Some(json!({"rules": session.prompt})),
        preamble: None,
        resume: session.resume.clone(),
        bypass: session.bypass,
        receipt: Some(acp::Receipt {
            method: "_x.ai/queue/changed".into(),
            pointer: "/runningPromptId".into(),
        }),
    })))
}
