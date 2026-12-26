//! Read-only per-agent routing/preflight. Contract roles opt in independently;
//! other roles keep the legacy engine, including in the same logical team.
#[cfg(test)]
#[path = "config_tests.rs"]
mod tests;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use team_agent_contract::contract::{
    session::CwdIdentity,
    types::{ProviderId, ScopeId, SeatId},
};
use team_agent_contract::host::{digest, digest_hex, process::resolve_cwd};
use thiserror::Error;

use super::prompt::{self, Prompt, Source};
use crate::cli::QuickStartArgs;
use crate::communication_mode::CommunicationMode;
use crate::compiler::split_front_matter;
use crate::model::yaml::Value;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("invalid contract configuration field {field} in {path:?}")]
    Invalid { path: PathBuf, field: &'static str },
    #[error("contract runtime capability is not available: {0}")]
    Unsupported(&'static str),
    #[error("{0}")]
    Arguments(String),
    #[error("contract configuration I/O: {0}")]
    Io(#[from] std::io::Error),
}

// Prompts intentionally have no Debug implementation and are never diagnostics.
#[derive(Clone, Serialize, Deserialize)]
pub struct RoleConfig {
    pub id: SeatId,
    pub provider: ProviderId,
    pub source: PathBuf,
    pub role: String,
    pub model: String,
    pub effort: Option<String>,
    pub bypass: bool,
    pub body: String,
    pub prompt: Prompt,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cli_args: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RuntimeFamily {
    Legacy,
    Contract,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemberRoute {
    pub id: String,
    pub provider: String,
    pub source: PathBuf,
    pub runtime: RuntimeFamily,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct TeamConfig {
    pub selector: String,
    pub label: String,
    pub scope: ScopeId,
    pub team_dir: PathBuf,
    pub workspace: CwdIdentity,
    pub objective: String,
    pub members: Vec<MemberRoute>,
    /// Only contract roles; the legacy member definitions are not rewritten.
    pub roles: Vec<RoleConfig>,
}

fn invalid(path: &Path, field: &'static str) -> ConfigError {
    ConfigError::Invalid {
        path: path.into(),
        field,
    }
}
fn text(meta: &Value, field: &'static str, path: &Path) -> Result<Option<String>, ConfigError> {
    match meta.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Str(value)) if !value.trim().is_empty() && !value.contains('\0') => {
            Ok(Some(value.clone()))
        }
        _ => Err(invalid(path, field)),
    }
}
fn required(meta: &Value, field: &'static str, path: &Path) -> Result<String, ConfigError> {
    text(meta, field, path)?.ok_or_else(|| invalid(path, field))
}
fn mode(meta: &Value, path: &Path) -> Result<Option<CommunicationMode>, ConfigError> {
    text(meta, "communication_mode", path)?
        .map(|value| {
            CommunicationMode::parse(&value).ok_or_else(|| invalid(path, "communication_mode"))
        })
        .transpose()
}

/// `contract_runtime` is an exact boolean. Every contract name selects its leaf
/// without it; `true` only insists that the provider be a contract leaf.
fn opted_in(meta: &Value, path: &Path) -> Result<bool, ConfigError> {
    match meta.get("contract_runtime") {
        None => Ok(false),
        Some(Value::Bool(value)) => Ok(*value),
        _ => Err(invalid(path, "contract_runtime")),
    }
}

/// A malformed explicit contract header cannot fall back to the default Pi worker.
fn malformed_contract_header(body: &str) -> bool {
    body.strip_prefix("---\n").is_some_and(|header| {
        let fields: Vec<(&str, &str)> = header
            .lines()
            .take_while(|line| *line != "---")
            .filter_map(|line| line.split_once(':'))
            .map(|(key, value)| (key.trim(), value.split('#').next().unwrap_or("").trim().trim_matches(['\'', '"'])))
            .collect();
        let opted_in = fields.iter().any(|(key, value)| *key == "contract_runtime" && *value == "true");
        opted_in || fields.iter().any(|(key, value)| *key == "provider" && super::registry::recognizes(value))
    })
}

/// None delegates exactly to the existing legacy/leader-only path. No native
/// command, model probe, config write or process is created by this selection.
pub fn read_team(args: &QuickStartArgs) -> Result<Option<TeamConfig>, ConfigError> {
    match prompt::roster_user_source() {
        (false, selected) => read_team_with_user_source(args, selected),
        (true, _) => read_team_scoped(args, (true, prompt::user_source), None, None),
    }
}

/// A unified framework user-policy source can be injected without making the
/// provider know its storage location. Tests use this port instead of real HOME.
pub fn read_team_with_user_source(
    args: &QuickStartArgs,
    user_source: impl FnOnce() -> Result<Option<Source>, ConfigError>,
) -> Result<Option<TeamConfig>, ConfigError> {
    read_team_inner(args, user_source, None, None)
}

/// Admit only the addressed seat's native capabilities; retain sibling routing
/// metadata without validating their model/auth/permission launch settings.
pub fn read_seat(args: &QuickStartArgs, seat: &str) -> Result<Option<TeamConfig>, ConfigError> {
    read_team_scoped(args, prompt::roster_user_source(), None, Some(seat))
}

/// Compile an admitted role-document change without first writing any file.
pub(crate) fn read_team_with_role_override(
    args: &QuickStartArgs,
    path: &Path,
    contents: &str,
    seat: &str,
) -> Result<Option<TeamConfig>, ConfigError> {
    read_team_scoped(args, prompt::roster_user_source(), Some((path, contents)), Some(seat))
}

pub(crate) fn read_start_declaration(
    workspace: &Path, directory: &Path, team: &str, source: &Path, contents: &str, seat: &str,
) -> Result<Option<TeamConfig>, ConfigError> {
    read_team_with_role_override(&QuickStartArgs {
        workspace:workspace.into(), agents_dir:directory.into(), name:None, team_id:Some(team.into()),
        yes:false, json:false, detail:false, backend:Some("tmux".into()),
    }, source, contents, seat)
}

fn read_team_inner(
    args: &QuickStartArgs,
    user_source: impl FnOnce() -> Result<Option<Source>, ConfigError>,
    role_override: Option<(&Path, &str)>,
    seat: Option<&str>,
) -> Result<Option<TeamConfig>, ConfigError> {
    read_team_scoped(args, (false, user_source), role_override, seat)
}

fn read_team_scoped(
    args: &QuickStartArgs,
    (pi_only, user_source): (bool, impl FnOnce() -> Result<Option<Source>, ConfigError>),
    role_override: Option<(&Path, &str)>,
    seat: Option<&str>,
) -> Result<Option<TeamConfig>, ConfigError> {
    let agents = args.agents_dir.join("agents");
    let entries = match std::fs::read_dir(&agents) {
        Ok(entries) => entries,
        Err(_) => return Ok(None),
    };
    let mut paths = Vec::new();
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) == Some("md") {
            paths.push(path);
        }
    }
    // A staged declaration can introduce the selected role before its file is
    // committed. Only the explicitly supplied override may be a virtual file.
    if let Some((source, _)) = role_override {
        if source.parent() == Some(agents.as_path()) && !paths.iter().any(|path| path == source) {
            paths.push(source.to_owned());
        }
    }
    let source_path = |path: &Path| -> Result<PathBuf, std::io::Error> {
        path.canonicalize().or_else(|error| {
            if error.kind() == std::io::ErrorKind::NotFound
                && role_override.is_some_and(|(source, _)| source == path) {
                let parent = path.parent().ok_or_else(|| std::io::Error::other("role source has no parent"))?;
                let name = path.file_name().ok_or_else(|| std::io::Error::other("role source has no filename"))?;
                Ok(parent.canonicalize()?.join(name))
            } else { Err(error) }
        })
    };
    paths.sort();
    let mut roles = Vec::new();
    let mut selected = false;
    for path in paths {
        let raw = match role_override.filter(|(source, _)| path == *source || path.canonicalize().ok().zip(source.canonicalize().ok()).is_some_and(|(left, right)| left == right)) {
            Some((_, contents)) => contents.to_owned(),
            None => match std::fs::read_to_string(&path) {
            Ok(raw) => raw,
            Err(error) if selected => return Err(error.into()),
            Err(_) => return Ok(None), // let the legacy compiler report its existing I/O error
            },
        };
        let (meta, body) = split_front_matter(&raw);
        let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
        // Only an unparsed header loses both keys; an omitted provider is the default `pi`.
        if meta.get("provider").is_none()
            && meta.get("contract_runtime").is_none()
            && malformed_contract_header(&normalized)
        {
            return Err(invalid(&path, "front matter"));
        }
        let addressed = seat.is_none_or(|seat| {
            meta.get("agent_id").or_else(|| meta.get("name")).and_then(Value::as_str)
                .or_else(|| path.file_stem().and_then(|name| name.to_str())) == Some(seat)
        });
        if addressed && (opted_in(&meta, &path)?
            || meta
                .get("provider")
                .and_then(Value::as_str)
                .is_some_and(super::registry::recognizes))
        {
            selected = true;
        }
        roles.push((path, raw, meta, body));
    }
    if !selected {
        return Ok(None);
    }
    if args
        .backend
        .as_deref()
        .is_some_and(|backend| backend != "tmux")
    {
        return Err(ConfigError::Unsupported(
            "contract native transport requires tmux",
        ));
    }
    let team_dir = args.agents_dir.canonicalize()?;
    let team_path = team_dir.join("TEAM.md");
    let team_source = Source::read(&team_path)?;
    let (team_meta, team_body) = split_front_matter(&team_source.contents);
    let label = args
        .name
        .clone()
        .or(text(&team_meta, "name", &team_path)?)
        .or_else(|| {
            team_dir
                .file_name()
                .and_then(|s| s.to_str())
                .map(str::to_owned)
        })
        .ok_or_else(|| invalid(&team_path, "name"))?;
    let selector = args.team_id.clone().unwrap_or_else(|| label.clone());
    if selector.trim().is_empty() || selector.chars().any(char::is_control) {
        return Err(invalid(&team_path, "team selector"));
    }
    let workspace =
        resolve_cwd(&args.workspace).map_err(|_| invalid(&args.workspace, "workspace identity"))?;
    let key =
        serde_json::to_vec(&(&workspace, &selector)).map_err(|_| invalid(&team_path, "scope"))?;
    let scope = ScopeId::new(format!("contract-{}", &digest_hex(digest(&key))[..32]))
        .map_err(|_| invalid(&team_path, "scope"))?;
    let objective = text(&team_meta, "objective", &team_path)?.unwrap_or(team_body);
    let mut load_user = Some(user_source);
    let mut user = None;
    let project = prompt::project_source(&workspace.path)?;
    let team_instructions = prompt::team_sources(&team_source, &team_meta)?;
    let team_mode = mode(&team_meta, &team_path)?.unwrap_or_default();
    let mut ids = BTreeSet::new();
    let mut compiled = Vec::new();
    let mut members = Vec::new();
    for (source, raw, meta, body) in roles {
        let id = text(&meta, "agent_id", &source)?
            .or(text(&meta, "name", &source)?)
            .or_else(|| {
                source
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .map(str::to_owned)
            })
            .ok_or_else(|| invalid(&source, "agent id"))?;
        if !ids.insert(id.clone()) {
            return Err(invalid(&source, "duplicate agent id"));
        }
        // `leader` is the framework's own forwarding route. A role of that name
        // on either runtime would shadow it, so refuse before any seat spawns.
        if id == "leader" {
            return Err(invalid(&source, "reserved worker id"));
        }
        let provider = text(&meta, "provider", &source)?.unwrap_or_else(|| "pi".into());
        let registration = super::registry::declared(&provider);
        let runtime = if registration.is_some() {
            RuntimeFamily::Contract
        } else {
            RuntimeFamily::Legacy
        };
        members.push(MemberRoute {
            id: id.clone(),
            provider: registration.map_or_else(|| provider.clone(), |descriptor| descriptor.identity.id.into()),
            source: source_path(&source)?,
            runtime,
        });
        if seat.is_some_and(|seat| seat != id) {
            continue;
        }
        if registration.is_none() && (opted_in(&meta, &source)? || super::registry::recognizes(&provider)) {
            return Err(invalid(&source, "provider"));
        }
        let Some(registration) = registration else {
            continue;
        };
        let provider =
            ProviderId::new(registration.identity.id).map_err(|_| invalid(&source, "provider"))?;
        let id = SeatId::new(id).map_err(|_| invalid(&source, "agent id"))?;
        if text(&meta, "auth_mode", &source)?.is_some_and(|value| value != "subscription")
            || text(&meta, "profile", &source)?.is_some()
        {
            return Err(ConfigError::Unsupported(
                "contract native providers use an existing subscription; API/profile mappings are unavailable",
            ));
        }
        let bypass = match meta.get("dangerously_skip_permissions") {
            None => false,
            Some(Value::Bool(value)) => *value,
            _ => return Err(invalid(&source, "dangerously_skip_permissions")),
        };
        if body.contains('\0') {
            return Err(invalid(&source, "role body"));
        }
        if meta.get("args").is_some() {
            return Err(ConfigError::Unsupported(
                "unregistered native arguments cannot override the managed launch plan",
            ));
        }
        let cli_args = crate::pi_args::from_yaml(&meta).map_err(ConfigError::Arguments)?;
        crate::native_args::validate(provider.as_str(), &cli_args).map_err(ConfigError::Arguments)?;
        let role = text(&meta, "role", &source)?.unwrap_or_else(|| id.as_str().into());
        let document = Source {
            path: source_path(&source)?,
            contents: raw,
        };
        let uses_user = !pi_only || provider.as_str() == team_agent_contract::providers::pi::ID;
        if uses_user {
            if let Some(load) = load_user.take() { user = load()?; }
        }
        let prompt = prompt::assemble(
            id.as_str(),
            &role,
            mode(&meta, &source)?.unwrap_or(team_mode),
            user.as_ref().filter(|_| uses_user),
            project.as_ref(),
            &document,
            &team_instructions,
        )?;
        compiled.push(RoleConfig {
            id,
            provider,
            source: document.path,
            role,
            model: required(&meta, "model", &source)?,
            effort: text(&meta, "effort", &source)?,
            bypass,
            body,
            prompt,
            cli_args,
        });
    }
    Ok(Some(TeamConfig {
        selector,
        label,
        scope,
        team_dir,
        workspace,
        objective,
        members,
        roles: compiled,
    }))
}
