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
fn front_matter(owner: &InstanceIdentity) -> String {
    format!(
        "---\nname: {}\ndescription: Team Agent owned teammate\nplugins: [../../{}]\ntools: [read_file, edit_file, write_file, run_command, manage_task, search_web]\n---\n\
         Use the advertised MCP tool for send_message. Only if this turn's tool list has no send_message, use run_command in the workspace to run team-agent send <recipient> --stdin with the message on standard input. Never use the CLI after attempting send_message for that message, even on failure or uncertainty.\n\n",
        agent_name(owner),
        plugin_name(owner)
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
        })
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
                (front_matter(owner) + prompt).into_bytes(),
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
            .and_then(|text| text.strip_prefix(&front_matter(&agent.owner)))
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
