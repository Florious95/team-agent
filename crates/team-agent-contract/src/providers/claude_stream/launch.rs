use super::{CATALOG, ID, PLATFORM, SERVER, UI};
use crate::{
    contract::{
        hooks::ReadBounds,
        plan::{CatalogObservation, EnvironmentDelta},
        types::*,
    },
    host::{command::*, digest, digest_hex, process::fingerprint_file},
    providers::{Installation, Invocation, Session},
};
use serde_json::json;
use std::{path::Path, time::Instant};

fn environment() -> EnvironmentDelta {
    EnvironmentDelta {
        remove: ["CLAUDECODE", "ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN"]
            .map(String::from)
            .into(),
        set: Default::default(),
    }
}

pub(super) fn discover(
    command: &PublicCommand,
    cwd: &Path,
    bounds: ReadBounds,
) -> Result<Installation, ContractError> {
    bounds.validate()?;
    if command.name != "claude" {
        return Err(ContractError::Mismatch("claude command"));
    }
    let started = Instant::now();
    let remaining = || bounds.deadline.saturating_sub(started.elapsed());
    let fingerprint = |path: &Path| {
        fingerprint_file(path, 1024 * 1024 * 1024, remaining())
            .map_err(|_| ContractError::Invalid("claude image"))
    };
    // Only the first public PATH entry is ever run. The image behind
    // wrappers is evidence for the supervisor's process fence, not an argv.
    let engine = command
        .native_image()
        .map_err(|_| ContractError::Invalid("claude on PATH"))?;
    let launcher = command.launch_entrypoint(fingerprint(&command.entry)?);
    let executable_sha256 = fingerprint(&engine)?;
    let receipt = RealCommandRunner::default().run(&CommandRequest {
        executable: command.entry.clone(),
        arguments: CATALOG.arguments.iter().map(Into::into).collect(),
        cwd: Some(cwd.into()),
        environment: environment(),
        stdin: None,
        budget: remaining(),
        limits: OutputLimits {
            stdout: bounds.max_output_bytes,
            stderr: bounds.max_output_bytes,
            stdin: 0,
        },
        reject_stdout: None,
    });
    let version = std::str::from_utf8(&receipt.stdout)
        .ok()
        .and_then(|s| s.trim().strip_suffix(" (Claude Code)"))
        .filter(|v| {
            receipt.success()
                && v.split('.').count() == 3
                && v.split('.').all(|part| part.parse::<u64>().is_ok())
        })
        .ok_or(ContractError::Invalid("claude --version"))?;
    if fingerprint(&command.entry)? != launcher.sha256 || fingerprint(&engine)? != executable_sha256
    {
        return Err(ContractError::Mismatch("claude changed during discovery"));
    }
    Ok(Installation {
        launcher,
        engine,
        catalog: CatalogObservation {
            provider: ProviderId::new(ID)?,
            native: NativeIdentity {
                version: version.into(),
                harness: "claude".into(),
                ui: UI.into(),
                platform: PLATFORM,
                executable_sha256,
            },
            schema: CATALOG.schema.into(),
            models: vec![],
        },
    })
}

pub(super) fn uuid(seed: &str) -> String {
    let mut bytes = digest(seed.as_bytes());
    bytes.0[6] = (bytes.0[6] & 0x0f) | 0x40;
    bytes.0[8] = (bytes.0[8] & 0x3f) | 0x80;
    let s = digest_hex(bytes);
    format!(
        "{}-{}-{}-{}-{}",
        &s[..8],
        &s[8..12],
        &s[12..16],
        &s[16..20],
        &s[20..32]
    )
}

// Both the planner and the relay reconstruct this private grant. The MCP
// arguments bind workspace, team, seat, instance and generation, including
// on resume, where command UUIDs must not repeat the old generation's.
pub(super) fn generation(s: &Session) -> String {
    uuid(&json!([ID, s.tools.arguments]).to_string())
}

fn valid_uuid(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
}

pub(super) fn invocation(s: &Session) -> Result<Invocation, ContractError> {
    if !nonblank(&s.model) || s.model.starts_with('-') {
        return Err(ContractError::Invalid("claude model"));
    }
    let tools = &s.tools;
    require_absolute(&tools.executable, "Claude MCP command")?;
    let command = tools
        .executable
        .to_str()
        .ok_or(ContractError::Invalid("Claude MCP path"))?;
    let config = json!({"mcpServers":{(SERVER):{
        "type":"stdio", "command":command, "args":tools.arguments, "env":tools.environment,
    }}});
    let mut arguments = vec![
        "-p".into(),
        "--input-format".into(),
        UI.into(),
        "--output-format".into(),
        UI.into(),
        "--verbose".into(),
        "--replay-user-messages".into(),
        "--permission-prompt-tool".into(),
        "stdio".into(),
        "--model".into(),
        s.model.clone(),
        "--append-system-prompt".into(),
        s.prompt.clone(),
        "--mcp-config".into(),
        config.to_string(),
        "--allowedTools".into(),
        format!("mcp__{SERVER}"),
    ];
    if let Some(effort) = &s.effort {
        arguments.extend(["--effort".into(), effort.clone()]);
    }
    if s.bypass {
        arguments.push("--dangerously-skip-permissions".into());
    } else {
        arguments.extend(["--permission-mode".into(), "default".into()]);
    }
    match &s.resume {
        Some(id) if valid_uuid(id) => arguments.extend(["--resume".into(), id.clone()]),
        Some(_) => return Err(ContractError::Invalid("claude resume UUID")),
        None => arguments.extend(["--session-id".into(), generation(s)]),
    }
    arguments.extend_from_slice(&s.arguments);
    Ok(Invocation {
        arguments,
        environment: environment(),
    })
}
