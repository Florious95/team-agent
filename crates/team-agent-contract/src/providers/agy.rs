//! Antigravity worker. Only the public command is launched. The agent and its
//! plugin are invocation-local files, never project or account configuration.
pub mod catalog;
pub mod descriptor;
pub mod interaction;
pub mod launcher;

pub use catalog::CATALOG_SOURCE;
pub use descriptor::{AGY_DESCRIPTOR, ID, UNVERIFIED};
pub use interaction::{CONTROLS, PROFILES};
pub use launcher as native;

use crate::contract::{descriptor::*, hooks::*, plan::*, types::*};
use crate::host::{digest, digest_hex};
use serde_json::json;
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    path::{Path, PathBuf},
};

// MCP arguments, environment and prompt bytes are not diagnostic payloads.
pub struct McpStdio {
    pub executable: PathBuf,
    pub arguments: Vec<String>,
    pub environment: BTreeMap<String, String>,
}
pub struct AgyAdapter {
    mcp: McpStdio,
    runtime: Option<native::RuntimeInstallation>,
    project: Option<PathBuf>,
    agent: Option<Agent>,
}

pub fn agent_name(owner: &InstanceIdentity) -> String {
    let key = format!(
        "agy-agent-v1\0{}\0{}\0{}\0{}",
        owner.scope.as_str(),
        owner.seat.as_str(),
        owner.instance.as_str(),
        owner.generation.0
    );
    format!("team-{}", &digest_hex(digest(key.as_bytes()))[..16])
}
// Native tool names must stay stable when the same seat resumes. The server's
// arguments, not its visible name, carry the instance and generation fence.
fn seat_suffix(owner: &InstanceIdentity) -> String {
    let key = format!(
        "agy-seat-v1\0{}\0{}",
        owner.scope.as_str(),
        owner.seat.as_str()
    );
    digest_hex(digest(key.as_bytes()))[..16].into()
}
pub fn server_name(owner: &InstanceIdentity) -> String {
    format!("team_{}", seat_suffix(owner))
}
fn plugin_name(owner: &InstanceIdentity) -> String {
    format!("team-{}", seat_suffix(owner))
}

fn directory(owner: &InstanceIdentity) -> PathBuf {
    PathBuf::from("agy").join(agent_name(owner))
}
#[derive(Clone)]
pub struct AgentSource {
    pub name: String,
    pub path: PathBuf,
    pub contents: String,
}

const AGENT_LIMIT: usize = 1024 * 1024;

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with(['.', '-'])
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

pub fn read_agent(name: &str, project: &Path, home: &Path) -> Result<AgentSource, String> {
    use std::io::Read;
    if !valid_name(name) {
        return Err("invalid agy agent name".into());
    }
    let local = project.join(".agents/agents");
    for directory in [local.clone(), home.join(".gemini/config/agents")] {
        if !directory.is_absolute() {
            continue;
        }
        let path = directory.join(format!("{name}.md"));
        let error = |reason: &str| format!("agy agent {}: {reason}", path.display());
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if !meta.is_file() => return Err(error("expected a regular file")),
            Ok(_) => (),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return Err(error("cannot inspect file")),
        }
        let mut bytes = Vec::new();
        std::fs::File::open(&path)
            .map_err(|_| error("cannot open file"))?
            .take(AGENT_LIMIT as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| error("cannot read file"))?;
        if bytes.len() > AGENT_LIMIT {
            return Err(error("file exceeds 1 MiB"));
        }
        let contents = String::from_utf8(bytes).map_err(|_| error("invalid UTF-8"))?;
        let source = AgentSource {
            name: name.into(),
            path: path.clone(),
            contents,
        };
        source.parse().map_err(error)?;
        return Ok(source);
    }
    Err(format!(
        "agy agent \"{name}\" not found in {} or ~/.gemini/config/agents",
        local.display()
    ))
}

// Copy arbitrary YAML fields as whole blocks. Only path fields need decoding:
// an owned agent lives in a different directory from the selected source.
struct Agent {
    fields: String,
    plugins: Vec<String>,
    body: String,
}

fn scalar(value: &str) -> Result<String, &'static str> {
    let value = value.trim();
    if value.starts_with('"') {
        return serde_json::from_str(value).map_err(|_| "invalid quoted scalar");
    }
    if let Some(rest) = value.strip_prefix('\'') {
        return rest
            .strip_suffix('\'')
            .map(|s| s.replace("''", "'"))
            .ok_or("unclosed quote");
    }
    Ok(value
        .split(" #")
        .next()
        .unwrap_or_default()
        .trim()
        .to_owned())
}

fn agent_paths(base: &Path, raw: &str) -> Result<Vec<String>, &'static str> {
    let raw = raw.trim();
    let mut paths = vec![];
    let mut add = |value: &str| -> Result<(), &'static str> {
        let name = scalar(value)?;
        if name.is_empty() {
            return Err("empty hook or plugin path");
        }
        let path = base
            .join(name)
            .canonicalize()
            .map_err(|_| "hook or plugin path does not exist")?;
        paths.push(
            path.to_str()
                .ok_or("invalid hook or plugin path")?
                .to_owned(),
        );
        Ok(())
    };
    if let Some(rest) = raw.strip_prefix('[') {
        let list = rest.strip_suffix(']').ok_or("unclosed path list")?;
        let mut start = 0;
        let mut quote = None;
        let mut escape = false;
        for (index, c) in list.char_indices() {
            if escape {
                escape = false;
            } else if quote == Some('"') && c == '\\' {
                escape = true;
            } else if quote == Some(c) {
                quote = None;
            } else if quote.is_none() && matches!(c, '"' | '\'') {
                quote = Some(c);
            } else if quote.is_none() && c == ',' {
                add(&list[start..index])?;
                start = index + 1;
            }
        }
        if quote.is_some() {
            return Err("unclosed path quote");
        }
        if !list[start..].trim().is_empty() {
            add(&list[start..])?;
        }
    } else {
        for line in raw
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.starts_with('#'))
        {
            add(line.strip_prefix("- ").unwrap_or(line))?;
        }
    }
    Ok(paths)
}

impl AgentSource {
    fn parse(&self) -> Result<Agent, &'static str> {
        if !valid_name(&self.name) || self.contents.len() > AGENT_LIMIT || !self.path.is_absolute()
        {
            return Err("invalid agy agent source");
        }
        let base = self.path.parent().ok_or("invalid agent directory")?;
        let mut lines = self.contents.split_inclusive('\n');
        let opening = lines
            .next()
            .filter(|line| line.trim_end() == "---")
            .ok_or("missing YAML front matter")?;
        let mut offset = opening.len();
        let mut fields = Vec::<(String, String)>::new();
        let mut seen = BTreeSet::new();
        loop {
            let line = lines.next().ok_or("unclosed YAML front matter")?;
            offset += line.len();
            if line.trim_end() == "---" {
                break;
            }
            if !line.starts_with(char::is_whitespace)
                && !line.starts_with('#')
                && !line.starts_with("- ")
            {
                // Native descriptions may contain unquoted colons; only split off the key.
                let (key, _) = line.split_once(':').ok_or("invalid YAML field")?;
                let key = scalar(key)?;
                if key.is_empty() || !seen.insert(key.clone()) {
                    return Err("duplicate top-level key");
                }
                fields.push((key, String::new()));
            }
            if let Some((_, block)) = fields.last_mut() {
                block.push_str(line);
            }
        }
        let mut agent = Agent {
            fields: String::new(),
            plugins: Vec::new(),
            body: self.contents[offset..].into(),
        };
        for (key, field) in fields {
            match key.as_str() {
                "name" | "description" => (),
                "plugins" | "hooks" => {
                    let raw = field.split_once(':').ok_or("invalid path list")?.1;
                    let paths = agent_paths(base, raw)?;
                    if key == "plugins" {
                        agent.plugins = paths;
                    } else {
                        let value = if raw.trim_start().starts_with(['[', '-']) || paths.len() != 1
                        {
                            json!(paths)
                        } else {
                            json!(paths[0])
                        };
                        agent.fields.push_str(&format!("hooks: {value}\n"));
                    }
                }
                _ => agent.fields.push_str(&field),
            }
        }
        Ok(agent)
    }

    pub fn leader_prefix(&self) -> Result<String, ContractError> {
        let agent = self.parse().map_err(ContractError::Invalid)?;
        Ok(agent.prefix("team-agent-leader", "Team Agent leader", None))
    }
}

impl Agent {
    fn prefix(&self, name: &str, description: &str, owner: Option<&InstanceIdentity>) -> String {
        let mut text = format!(
            "---\nname: {name}\ndescription: {description}\n{}",
            self.fields
        );
        let mut plugins = self.plugins.clone();
        if let Some(owner) = owner {
            plugins.push(format!("../../{}", plugin_name(owner)));
        }
        if !plugins.is_empty() {
            text.push_str(&format!("plugins: {}\n", json!(plugins)));
        }
        text.push_str("---\n");
        if let Some(owner) = owner {
            text.push_str(&delivery(owner));
        }
        text.push_str(&self.body);
        text.push_str("\n\n");
        text
    }
}

fn delivery(owner: &InstanceIdentity) -> String {
    format!(
        "Team messages use only the MCP server {}_{}: call its send_message tool (arguments to and content). A built-in send_message that takes a conversation ID as its recipient is not the team tool; never use it for team messages. Only if this turn's tools give you no way to call that MCP server, use run_command in the workspace to run team-agent send <recipient> --stdin with the message on standard input. Never use the CLI after attempting the MCP call for that message, even on failure or uncertainty.\n\n",
        plugin_name(owner), server_name(owner)
    )
}

fn status_line(owner: &InstanceIdentity) -> String {
    // Missing or null conversation_id is the fresh, unallocated state. Never
    // display the rest of the native JSON (which can include account details).
    format!(
        r#"sed -E -e 's/.*"conversation_id"[[:space:]]*:[[:space:]]*"([^"]*)".*/\1/' -e 't found' -e 's/.*//' -e ':found' -e 's/^/team-agent-seat {} session=/'"#,
        server_name(owner)
    )
}

impl AgyAdapter {
    pub fn new(mcp: McpStdio) -> Result<Self, ContractError> {
        require_absolute(&mcp.executable, "agy MCP executable")?;
        if mcp.executable.to_str().is_none() || mcp.arguments.iter().any(|arg| arg.contains('\0')) {
            return Err(ContractError::Invalid("agy MCP arguments"));
        }
        EnvironmentDelta {
            remove: BTreeSet::new(),
            set: mcp
                .environment
                .iter()
                .map(|(key, value)| (key.clone(), value.into()))
                .collect(),
        }
        .validate()?;
        Ok(Self {
            mcp,
            runtime: None,
            project: None,
            agent: None,
        })
    }

    pub fn with_agent(mut self, source: AgentSource) -> Result<Self, ContractError> {
        self.agent = Some(source.parse().map_err(ContractError::Invalid)?);
        Ok(self)
    }

    fn front_matter(&self, owner: &InstanceIdentity) -> String {
        if let Some(agent) = &self.agent {
            return agent.prefix(&agent_name(owner), "Team Agent owned teammate", Some(owner));
        }
        format!(
            "---\nname: {}\ndescription: Team Agent owned teammate\nplugins: [../../{}]\ntools: [read_file, edit_file, write_file, run_command, manage_task, search_web]\n---\n{}",
            agent_name(owner), plugin_name(owner), delivery(owner)
        )
    }
    pub fn with_runtime(mut self, runtime: native::RuntimeInstallation) -> Self {
        self.runtime = Some(runtime);
        self
    }
    pub fn with_project(mut self, project: PathBuf) -> Result<Self, ContractError> {
        require_absolute(&project, "agy project directory")?;
        self.project = Some(project);
        Ok(self)
    }
    pub fn hooks(&self) -> ProviderHooks<'_> {
        ProviderHooks {
            catalog: HookBinding::Bound(self),
            plan: HookBinding::Bound(self),
            materialize: HookBinding::Bound(self),
            session: HookBinding::Bound(self),
            semantic: HookBinding::Bound(self),
            interaction: HookBinding::Bound(self),
            fork: HookBinding::Unverified(descriptor::FORK),
        }
    }

    fn resources(
        &self,
        owner: &InstanceIdentity,
        root: &Path,
        prompt: &str,
    ) -> Result<[OwnedResourceRequest; 3], ContractError> {
        let dir = directory(owner);
        let plugin = plugin_name(owner);
        let mut server = json!({"command": self.mcp.executable, "args": self.mcp.arguments});
        if !self.mcp.environment.is_empty() {
            server["env"] = json!(self.mcp.environment);
        }
        let config = json!({"mcpServers": {(server_name(owner)): server}});
        let file = |kind, relative, contents| -> Result<_, ContractError> {
            Ok(OwnedResourceRequest {
                owner: owner.clone(),
                kind,
                path: OwnedPath::new(root.into(), relative)?,
                contents,
            })
        };
        Ok([
            file(
                ResourceKind::AgentConfig,
                dir.join(".agents/agents")
                    .join(format!("{}.md", agent_name(owner))),
                (self.front_matter(owner) + prompt).into_bytes(),
            )?,
            file(
                ResourceKind::McpConfig,
                dir.join(&plugin).join("plugin.json"),
                json!({"name": plugin}).to_string().into_bytes(),
            )?,
            file(
                ResourceKind::McpConfig,
                dir.join(plugin).join("mcp_config.json"),
                config.to_string().into_bytes(),
            )?,
        ])
    }
}

impl PlanHook for AgyAdapter {
    fn plan(&self, resolved: &ResolvedLaunch) -> Result<LaunchPlan, ContractError> {
        let r = resolved.request();
        if resolved.provider().as_str() != ID {
            return Err(ContractError::UnknownProvider);
        }
        if !PROFILES[0].matches_native(&r.native)
            || r.channel != Channel::Tmux
            || !matches!(r.operation, Operation::Fresh | Operation::Resume)
            || r.mode != LaunchMode::FullWorker
            || r.auth != AuthMode::NativeSubscription
        {
            return Err(ContractError::Invalid("agy TUI launch scope"));
        }
        let Some(runtime) = self.runtime.as_ref().filter(|runtime| {
            r.native == runtime.native
                && r.paths.executable == runtime.engine
                && r.paths.launcher == runtime.launcher()
        }) else {
            return Err(ContractError::Unverified {
                field: "agy native identity",
                reason: UNVERIFIED,
            });
        };
        if self.mcp.executable != r.paths.candidate {
            return Err(ContractError::Mismatch("MCP candidate"));
        }
        if self.project.as_ref() != Some(&r.paths.cwd.path) {
            return Err(ContractError::Mismatch("agy project cwd"));
        }
        let root = &r.paths.runtime_root;
        let dir = root.join(directory(&r.identity));
        let cwd = r
            .paths
            .cwd
            .path
            .to_str()
            .ok_or(ContractError::Invalid("agy project UTF-8"))?;
        let private = dir
            .to_str()
            .ok_or(ContractError::Invalid("agy directory UTF-8"))?;
        let settings = json!({
            "trustedWorkspaces": [cwd, private],
            "statusLine": {"type": "command", "command": status_line(&r.identity)}
        });
        let mut arguments: Vec<OsString> = vec![
            "--add-dir".into(),
            dir.into_os_string(),
            "--agent".into(),
            agent_name(&r.identity).into(),
            "--settings".into(),
            settings.to_string().into(),
            "--model".into(),
            resolved
                .model()
                .ok_or(ContractError::Invalid("agy exact model"))?
                .into(),
        ];
        let bypass = if r.bypass {
            let index = arguments.len();
            arguments.push("--dangerously-skip-permissions".into());
            CarrierUse::Specified(CarrierRef::Arguments(vec![index]))
        } else {
            CarrierUse::NotRequested
        };
        match resolved.expected_session() {
            ExpectedSession::CaptureAfterLaunch => {}
            ExpectedSession::Resume(binding)
                if interaction::uuid(binding.native_session.as_str()) =>
            {
                arguments
                    .push(format!("--conversation={}", binding.native_session.as_str()).into());
            }
            _ => return Err(ContractError::Invalid("agy session UUID")),
        }
        let effort = match resolved.effort() {
            EffortResolution::Unspecified => CarrierUse::NotRequested,
            EffortResolution::Ignored { reason, .. } => CarrierUse::NotCarried(*reason),
            EffortResolution::Pass(_) => return Err(ContractError::Invalid("agy effort carrier")),
        };
        let prompt = r
            .prompt
            .as_deref()
            .ok_or(ContractError::Invalid("agy worker prompt"))?;
        let files = self.resources(&r.identity, root, prompt)?;
        Ok(LaunchPlan {
            launcher: r.paths.launcher.clone(),
            executable: runtime.engine.clone(),
            executable_inputs: vec![],
            cwd: r.paths.cwd.path.clone(),
            arguments,
            environment: EnvironmentDelta {
                remove: BTreeSet::from([
                    "GEMINI_API_KEY".into(),
                    "GOOGLE_API_KEY".into(),
                    "AGY_ADC_AUTH".into(),
                ]),
                set: BTreeMap::new(),
            },
            expected_session: resolved.expected_session().clone(),
            carriers: CarrierReport {
                model: CarrierUse::Specified(CarrierRef::Arguments(vec![6, 7])),
                prompt: CarrierUse::Specified(CarrierRef::Resource(files[0].path.clone())),
                mcp: CarrierUse::Specified(CarrierRef::Resource(files[2].path.clone())),
                bypass,
                effort,
            },
            materialization: files.into(),
        })
    }
}

impl MaterializeHook for AgyAdapter {
    fn materialize(
        &self,
        requests: &[OwnedResourceRequest],
        io: &mut dyn OwnedIo,
    ) -> Result<MaterializeReceipt, PartialFailure> {
        let invalid = || PartialFailure {
            error: ContractError::Invalid("exact agy owned agent, plugin and server required"),
            receipt: MaterializeReceipt { resources: vec![] },
        };
        let [agent, _, _] = requests else {
            return Err(invalid());
        };
        let prompt = std::str::from_utf8(&agent.contents)
            .ok()
            .and_then(|text| text.strip_prefix(&self.front_matter(&agent.owner)))
            .filter(|text| nonblank(text))
            .ok_or_else(invalid)?;
        let expected = self
            .resources(&agent.owner, agent.path.root(), prompt)
            .map_err(|_| invalid())?;
        if requests != expected {
            return Err(invalid());
        }

        let mut resources = Vec::new();
        for request in requests {
            let receipt = match io.create_exclusive(request) {
                Ok(receipt) => receipt,
                Err(failure) => {
                    resources.extend(failure.receipt.resources);
                    return Err(PartialFailure {
                        error: failure.error,
                        receipt: MaterializeReceipt { resources },
                    });
                }
            };
            let valid = receipt.path == request.path
                && receipt.owner == request.owner
                && receipt.kind == request.kind
                && receipt.exclusive
                && receipt.disposition == ResourceDisposition::OwnedRemovable
                && matches!(receipt.write_effect, ResourceWriteEffect::Written { bytes_sha256 } if bytes_sha256 == digest(&request.contents));
            resources.push(receipt);
            if !valid {
                return Err(PartialFailure {
                    error: ContractError::Mismatch("agy materialization receipt"),
                    receipt: MaterializeReceipt { resources },
                });
            }
        }
        Ok(MaterializeReceipt { resources })
    }
}
