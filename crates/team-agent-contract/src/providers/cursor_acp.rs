//! Legacy Cursor ACP worker. The public launcher and the observed process
//! image serve different purposes: only the launcher can start a session.
use super::{
    unverified, Installation, Invocation, Launch, ModelVerification, Session, StructuredLeaf,
};
use crate::contract::{
    delivery::{InputProfile, ProfileIdentity},
    descriptor::*,
    hooks::ReadBounds,
    plan::{CatalogObservation, EnvironmentDelta},
    types::{Support::*, *},
};
use crate::host::{
    command::{CommandRequest, CommandRunner, OutputLimits, PublicCommand, RealCommandRunner},
    process::{child_image, fingerprint_file, fingerprint_open_file},
};
use crate::structured::{acp, Dialect};
use serde_json::json;
use std::{
    fs::File,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

pub const ID: &str = "cursor_acp";
const BINARY: &str = "cursor-agent";
const SERVER: &str = "team_orchestrator";
const VERSION: CatalogSource = CatalogSource {
    arguments: &["--version"],
    schema: "cursor-acp-version-v1",
};
const UNVERIFIED: Reason = Reason {
    code: "cursor-acp-unverified",
    message: "cursor_acp: only version, initialization and signed-out rejection verified; leadership, conversation, resume, tool visibility, model and bypass effects remain unverified",
};
const EFFORT: Reason = Reason {
    code: "cursor-acp-effort",
    message: "cursor_acp does not accept reasoning effort",
};
const PROFILE: InputProfile = InputProfile {
    id: "cursor-acp-v1",
    identity: ProfileIdentity::RuntimeCaptured,
    harness: BINARY,
    ui: "acp",
    platform: if cfg!(target_os = "macos") {
        Platform::MacOs
    } else {
        Platform::Linux
    },
    channel: Channel::Acp,
    // SHA-256 of cursor-agent acp:session/prompt:single-flight:v1
    policy_sha256: Digest([
        14, 39, 128, 76, 209, 35, 240, 42, 17, 0, 199, 166, 224, 159, 194, 49, 252, 142, 61, 122,
        7, 93, 193, 68, 97, 99, 175, 180, 132, 105, 138, 116,
    ]),
    operations: &[
        Operation::FirstBusiness,
        Operation::OrdinarySend,
        Operation::SessionInspect,
        Operation::Stop,
    ],
    policy: Unsupported(Reason {
        code: "structured-no-keys",
        message: "Only the ACP channel can submit input",
    }),
};

pub static LEAF: StructuredLeaf = {
    let mut leaf = unverified(ID, BINARY, UNVERIFIED.message);
    let d = &mut leaf.descriptor;
    d.identity.display_name = "Cursor ACP (legacy)";
    d.identity.leader = Unverified(UNVERIFIED);
    d.model.selection = Supported(ModelSelection::NativeDefaultOrOpaqueId);
    d.model.catalog = Supported(VERSION);
    d.effort.admission = [const { EffortAdmission::Reject(EFFORT) }; 6];
    d.auth.subscription = Supported(AuthMechanism::NativeExistingSession);
    d.bypass.intent = Supported(BypassPolicy {
        enabled_arguments: &["--force"],
        requires_startup_consent: false,
    });
    // Argument zero of the relay plan is a private grant. Neither the prompt
    // nor the MCP definition belongs in the native command line or a file.
    d.prompt.carrier = Supported(PromptCarrier::Argv);
    d.mcp.carrier = Supported(McpCarrier::Argv);
    d.mcp.isolation = McpIsolation::AmbientExcluded;
    d.tool_names.naming = Supported(ToolNaming::StaticServer { key: SERVER });
    d.session.resume = Supported(ResumeMode::ExactId);
    d.input.profiles = Supported(&[PROFILE]);
    d.probe_sources.process = Supported(ProbeSource::Host);
    d.probe_sources.pane = Supported(ProbeSource::Host);
    d.probe_sources.server = Supported(ProbeSource::ServerLifecycle);
    d.probe_sources.client_binding = Unverified(UNVERIFIED);
    d.probe_sources.round_trip = Unverified(UNVERIFIED);
    d.probe_sources.semantic = Unverified(UNVERIFIED);
    leaf.launch = Supported(Launch {
        discover,
        server_key: |_| SERVER.into(),
        invocation,
        dialect,
        accept_model: |requested, observed| match observed {
            None => Ok(ModelVerification::Unverified),
            Some(actual) if actual == requested => Ok(ModelVerification::Verified),
            Some(_) => Err("cursor_acp: session model does not match requested model".into()),
        },
        // Legacy Cursor stays alive after EOF. The relay owns TERM and escalation.
        eof_grace: Duration::from_millis(100),
    });
    leaf
};

fn environment() -> EnvironmentDelta {
    EnvironmentDelta {
        remove: ["CURSOR_API_KEY".into(), "CURSOR_API_ENDPOINT".into()].into(),
        set: Default::default(),
    }
}

fn legacy_version(text: &str) -> bool {
    let Some((date, revision)) = text.split_once('-') else {
        return false;
    };
    let mut fields = date.split('.');
    let (Some(year), Some(month), Some(day), None) =
        (fields.next(), fields.next(), fields.next(), fields.next())
    else {
        return false;
    };
    year.len() == 4
        && month.len() == 2
        && day.len() == 2
        && [year, month, day]
            .iter()
            .all(|s| s.bytes().all(|b| b.is_ascii_digit()))
        && ("01"..="12").contains(&month)
        && ("01"..="31").contains(&day)
        && (1..=40).contains(&revision.len())
        && revision.bytes().all(|b| b.is_ascii_hexdigit())
}

fn discover(
    command: &PublicCommand,
    cwd: &Path,
    bounds: ReadBounds,
) -> Result<Installation, ContractError> {
    bounds.validate()?;
    if command.name != BINARY {
        return Err(ContractError::Mismatch("cursor_acp public command"));
    }
    const MAX_IMAGE: u64 = 512 * 1024 * 1024;
    let start = Instant::now();
    let remaining = || bounds.deadline.saturating_sub(start.elapsed());
    let hash = fingerprint_file(&command.entry, MAX_IMAGE, remaining())
        .map_err(|_| ContractError::Invalid("cursor_acp launcher"))?;
    let mut env = environment();
    env.set.insert("PATH".into(), command.search_path.clone());
    let request = CommandRequest {
        executable: command.entry.clone(),
        arguments: vec!["--version".into()],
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
    };
    // Follow exec transitions only on our own child. Keep the last image open
    // so hashing it cannot delay the probe or depend on installation layout.
    let mut image: Option<(PathBuf, File)> = None;
    let output = RealCommandRunner::default().run_observed(&request, &mut |pid| {
        let Some((_, path, handle)) = child_image(pid) else {
            return;
        };
        if image.as_ref().is_none_or(|(prior, _)| *prior != path) {
            image = File::open(handle).ok().map(|file| (path, file));
        }
    });
    let version = std::str::from_utf8(&output.stdout)
        .unwrap_or_default()
        .trim();
    if version.starts_with("grok") || version.contains("[unified]") {
        return Err(ContractError::Invalid(
            "cursor_acp requires legacy Cursor; use grok_acp for unified Grok Build",
        ));
    }
    if !output.success() || !legacy_version(version) {
        return Err(ContractError::Invalid(
            "cursor_acp: unrecognized cursor-agent version",
        ));
    }
    let (engine, mut file) =
        image.ok_or(ContractError::Invalid("cursor_acp image not observed"))?;
    let executable_sha256 = fingerprint_open_file(&mut file, MAX_IMAGE, remaining())
        .map_err(|_| ContractError::Invalid("cursor_acp image fingerprint"))?;
    Ok(Installation {
        launcher: command.launch_entrypoint(hash),
        engine,
        catalog: CatalogObservation {
            provider: ProviderId::new(ID)?,
            native: NativeIdentity {
                version: version.into(),
                harness: PROFILE.harness.into(),
                ui: PROFILE.ui.into(),
                platform: PROFILE.platform,
                executable_sha256,
            },
            schema: VERSION.schema.into(),
            models: Vec::new(),
        },
    })
}

fn invocation(session: &Session) -> Result<Invocation, ContractError> {
    if !nonblank(&session.model) {
        return Err(ContractError::Invalid("cursor_acp requires a model"));
    }
    if session.effort.is_some() {
        return Err(ContractError::EffortRejected(EFFORT));
    }
    let mut arguments = vec!["--model".into(), session.model.clone()];
    if session.bypass {
        arguments.push("--force".into());
    }
    arguments.extend_from_slice(&session.arguments);
    arguments.push("acp".into());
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
        .ok_or("cursor_acp: invalid tool command")?;
    let env: Vec<_> = tools
        .environment
        .iter()
        .map(|(name, value)| json!({"name": name, "value": value}))
        .collect();
    Ok(Box::new(acp::Acp::new(acp::Options {
        cwd: session.cwd.clone(),
        mcp_servers: vec![
            json!({"name": SERVER, "command": command, "args": tools.arguments, "env": env}),
        ],
        preamble: Some(session.prompt.clone()),
        bypass: session.bypass,
        resume: session.resume.clone(),
        ..Default::default()
    })))
}
