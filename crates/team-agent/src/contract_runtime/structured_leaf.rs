//! Runtime bridge for single-flight structured workers. Only the private
//! generation grant carries session options. No tool or prompt goes to a shell.
use super::{config::ConfigError, discovery::Discovery, registry::NativeRuntime};
use std::path::Path;
use team_agent_contract::{
    contract::{descriptor::ProviderDescriptor, hooks::*, plan::*, session::*, types::*},
    host::{command::PublicCommand, digest},
    providers::{structured_leaf, Launch, Session, Tools, UNVERIFIED},
};

pub(crate) fn admit(id: &ProviderId) -> Result<(), ConfigError> {
    if let Some(leaf) = structured_leaf(id.as_str()) {
        if let Support::Unverified(reason) | Support::Unsupported(reason) = &leaf.launch {
            return Err(ConfigError::Unsupported(reason.message));
        }
        if !leaf.descriptor.auth.subscription.is_supported() {
            return Err(ConfigError::Unsupported(leaf.descriptor.identity.id));
        }
    }
    Ok(())
}

pub(super) fn leaf_launch(d: &ProviderDescriptor) -> Result<&'static Launch, ContractError> {
    structured_leaf(d.identity.id)
        .ok_or(ContractError::UnknownProvider)?
        .launch
        .require(d.identity.id)
}

pub(super) fn discover(
    d: &ProviderDescriptor,
    command: PublicCommand,
    cwd: &Path,
    bounds: ReadBounds,
) -> Result<Discovery, ContractError> {
    let installation = (leaf_launch(d)?.discover)(&command, cwd, bounds)?;
    let catalog = &installation.catalog;
    catalog.native.validate()?;
    if catalog.provider.as_str() != d.identity.id
        || catalog.schema != d.model.catalog.require("native catalog source")?.schema
        || installation.launcher != command.launch_entrypoint(installation.launcher.sha256)
    {
        return Err(ContractError::Mismatch("structured runtime"));
    }
    Ok(Discovery {
        command,
        catalog: catalog.clone(),
        native: catalog.native.clone(),
        engine: installation.engine.clone(),
        runtime: Some(NativeRuntime::Structured(installation)),
    })
}

pub(super) struct Adapter {
    pub descriptor: &'static ProviderDescriptor,
    pub tools: Tools,
    pub arguments: Vec<String>,
    pub catalog: Option<CatalogObservation>,
}

impl Adapter {
    pub fn hooks(&self) -> ProviderHooks<'_> {
        ProviderHooks {
            plan: HookBinding::Bound(self),
            session: HookBinding::Bound(self),
            catalog: HookBinding::Bound(self),
            materialize: HookBinding::NotRequired(UNVERIFIED),
            interaction: HookBinding::NotRequired(UNVERIFIED),
            semantic: HookBinding::NotRequired(UNVERIFIED),
            fork: HookBinding::Unverified(UNVERIFIED),
        }
    }
}

impl CatalogHook for Adapter {
    fn discover(
        &self,
        request: &CatalogRequest,
        _host: &mut dyn BoundedReadHost,
    ) -> Result<CatalogObservation, ReadFailure> {
        self.catalog
            .as_ref()
            .filter(|c| {
                c.provider == request.provider
                    && c.native == request.native
                    && c.schema == request.source.schema
            })
            .cloned()
            .ok_or(ReadFailure::Error(ContractError::Mismatch(
                "structured catalog",
            )))
    }
}

impl PlanHook for Adapter {
    fn plan(&self, resolved: &ResolvedLaunch) -> Result<LaunchPlan, ContractError> {
        let r = resolved.request();
        if resolved.provider().as_str() != self.descriptor.identity.id {
            return Err(ContractError::Mismatch("structured leaf"));
        }
        let session = Session {
            cwd: r.paths.cwd.path.clone(),
            tools: self.tools.clone(),
            arguments: self.arguments.clone(),
            model: resolved.model().ok_or(ContractError::UnknownModel)?.into(),
            effort: match resolved.effort() {
                EffortResolution::Pass(e) => Some(e.as_str().into()),
                _ => None,
            },
            prompt: r
                .prompt
                .clone()
                .ok_or(ContractError::Invalid("worker prompt required"))?,
            bypass: r.bypass,
            resume: r
                .resume
                .as_ref()
                .map(|v| v.binding.native_session.as_str().into()),
        };
        let invocation = (leaf_launch(self.descriptor)?.invocation)(&session)?;
        // The first relay argument is transferred into relay-grant by the host
        // before constructing the launch script. All others are native argv.
        let grant =
            serde_json::to_string(&session).map_err(|_| ContractError::Invalid("relay grant"))?;
        let arguments = std::iter::once(grant)
            .chain(invocation.arguments)
            .map(Into::into)
            .collect();
        let carried = || CarrierUse::Specified(CarrierRef::Arguments(vec![0]));
        Ok(LaunchPlan {
            executable: r.paths.executable.clone(),
            launcher: r.paths.launcher.clone(),
            cwd: r.paths.cwd.path.clone(),
            expected_session: resolved.expected_session().clone(),
            arguments,
            environment: invocation.environment,
            executable_inputs: vec![],
            materialization: vec![],
            carriers: CarrierReport {
                model: carried(),
                prompt: carried(),
                mcp: carried(),
                bypass: if r.bypass {
                    carried()
                } else {
                    CarrierUse::NotRequested
                },
                effort: match resolved.effort() {
                    EffortResolution::Unspecified => CarrierUse::NotRequested,
                    EffortResolution::Ignored { reason, .. } => CarrierUse::NotCarried(*reason),
                    EffortResolution::Pass(_) => carried(),
                },
            },
        })
    }
}

impl SessionHook for Adapter {
    fn bind(&self, e: &ScopedSessionEvidence) -> Result<ResumeBinding, ContractError> {
        if e.provider.as_str() != self.descriptor.identity.id
            || e.origin != CaptureOrigin::CurrentNativeSession
            || e.evidence_sha256 != digest(&e.record)
            || !self
                .descriptor
                .input
                .profiles
                .require("structured profile")?
                .iter()
                .any(|p| p.matches_native(&e.native))
        {
            return Err(ContractError::Mismatch("structured session"));
        }
        let id =
            std::str::from_utf8(&e.record).map_err(|_| ContractError::Invalid("session id"))?;
        Ok(ResumeBinding {
            provider: e.provider.clone(),
            native_session: NativeSessionId::new(id)?,
            storage: SessionStorage::Local,
            cwd: e.cwd.clone(),
            native: e.native.clone(),
            source: e.scope.identity.clone(),
            origin: e.origin,
            evidence_kind: e.evidence_kind,
            evidence_sha256: e.evidence_sha256,
            backing: None,
        })
    }
}
