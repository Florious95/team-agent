use super::store::*;
use super::Error;
use crate::contract::delivery::DeliveryEffect;
use crate::contract::descriptor::{
    ProviderDescriptor, ResourceDisposition, ResourceKind, ResumeMode,
};
use crate::contract::fork::*;
use crate::contract::hooks::*;
use crate::contract::plan::*;
use crate::contract::probe::ProcessIdentity;
use crate::contract::session::*;
use crate::contract::types::*;
use crate::runtime::delivery::InjectionDisposition;

/// Framework port, not an eighth adapter hook. Implementations must fence every
/// OS action by scope/endpoint + process birth identity. Control uses K2's sole
/// physical executor, never send-keys or an adapter-owned queue.
pub struct SpawnedProcess {
    pub process: ProcessIdentity,
    pub endpoint: String,
    pub pane: String,
    pub binding_key: String,
    pub physical: Option<crate::host::transport::TargetReceipt>,
}

pub trait LifecycleHost {
    fn spawn(
        &mut self,
        descriptor: &ProviderDescriptor,
        resolved: &ResolvedLaunch,
        seat: &SeatRecord,
        plan: &LaunchPlan,
    ) -> Result<SpawnedProcess, Error>;
    fn spawn_observed(
        &mut self,
        descriptor: &ProviderDescriptor,
        resolved: &ResolvedLaunch,
        seat: &SeatRecord,
        plan: &LaunchPlan,
        _observe: &mut dyn FnMut(&crate::host::transport::SpawnObservation) -> Result<(), Error>,
    ) -> Result<SpawnedProcess, Error> {
        self.spawn(descriptor, resolved, seat, plan)
    }
    fn reconcile_spawn(
        &mut self,
        _seat: &SeatRecord,
        _observation: &crate::host::transport::SpawnObservation,
    ) -> Result<Option<SpawnedProcess>, Error> {
        Err(Error::Host("physical spawn reconciliation unavailable"))
    }
    fn stop(&mut self, seat: &SeatRecord) -> Result<(), Error>;
    fn stop_receipt(&self) -> Option<StopReceipt> {
        None
    }
    fn control(
        &mut self,
        seat: &SeatRecord,
        control: &NativeControl,
    ) -> Result<DeliveryEffect, Error>;
    fn session_evidence(&mut self, seat: &SeatRecord) -> Result<ScopedSessionEvidence, Error>;
    /// Must compare fresh owner/generation, exclusive inode/hash and sharing
    /// state. A receipt is attribution, NOT deletion authority. False preserves.
    fn remove_owned(&mut self, resource: &OwnedResourceReceipt) -> Result<bool, Error>;
}

pub struct Adapter<'a> {
    pub descriptor: &'a ProviderDescriptor,
    pub hooks: &'a ProviderHooks<'a>,
    pub catalog: Option<&'a CatalogObservation>,
}
pub struct Routing {
    pub pane: String,
    pub binding_key: String,
    pub server_key: String,
}

pub struct Lifecycle<'a> {
    pub store: &'a mut dyn SeatAuthority,
    pub host: &'a mut dyn LifecycleHost,
    pub io: &'a mut dyn OwnedIo,
}

impl Lifecycle<'_> {
    /// F0 is pure. A rejected model/effort/resume never stops the old process.
    pub fn startup(
        &mut self,
        adapter: &Adapter<'_>,
        request: &LaunchRequest,
        routing: Routing,
        id: OperationId,
    ) -> Result<OperationRecord, Error> {
        self.startup_with_parent(adapter, request, routing, id, None, None)
    }

    /// Convert only the exact admitted framework route. Its rollback receipt is
    /// persisted together with F0, before any native resource can be created.
    pub fn startup_replacing_peer(
        &mut self,
        adapter: &Adapter<'_>,
        request: &LaunchRequest,
        routing: Routing,
        id: OperationId,
        peer: &super::forward::FrameworkPeer,
    ) -> Result<OperationRecord, Error> {
        self.startup_with_parent(adapter, request, routing, id, None, Some(peer))
    }

    /// Replace the exact parent with a fresh native session when no resumable
    /// binding exists. This is still a Restart transaction with parent rollback.
    pub fn restart_fresh(
        &mut self,
        adapter: &Adapter<'_>,
        request: &LaunchRequest,
        routing: Routing,
        id: OperationId,
        parent: &InstanceIdentity,
    ) -> Result<OperationRecord, Error> {
        if request.operation != Operation::Fresh || request.resume.is_some() {
            return Err(Error::Invalid("fresh restart request"));
        }
        self.startup_with_parent(adapter, request, routing, id, Some(parent), None)
    }

    fn startup_with_parent(
        &mut self,
        adapter: &Adapter<'_>,
        request: &LaunchRequest,
        routing: Routing,
        id: OperationId,
        fresh_parent: Option<&InstanceIdentity>,
        peer: Option<&super::forward::FrameworkPeer>,
    ) -> Result<OperationRecord, Error> {
        if !matches!(request.operation, Operation::Fresh | Operation::Resume) {
            return Err(Error::Invalid("startup operation"));
        }
        let resolved = resolve_launch(adapter.descriptor, adapter.hooks, request, adapter.catalog)?;
        let plan = adapter.hooks.plan.require("H2")?.plan(&resolved)?;
        validate_launch_plan(adapter.descriptor, &resolved, &plan)?;
        let parent = if let Some(parent) = fresh_parent {
            Some(self.store.assert_current(parent)?)
        } else if request.operation == Operation::Resume {
            let resume = request.resume.as_ref().ok_or(Error::Fence)?;
            let parent = self.store.assert_current(&resume.expected_source)?;
            let mut source = parent.session.clone().ok_or(Error::Fence)?;
            // A framework-admitted resume may refresh this exact owned source's
            // CWD evidence in its binding's format. Stable source evidence must
            // still match the live directory; never relax general CWD equality.
            if (!crate::host::process::stable_cwd(&source.cwd)
                || crate::host::process::cwd_matches(&source.cwd).map_err(|_| Error::Fence)?)
                && source.cwd.path == resume.binding.cwd.path
                && crate::host::process::cwd_matches(&resume.binding.cwd).map_err(|_| Error::Fence)?
            {
                source.cwd = resume.binding.cwd.clone();
            }
            if source != resume.binding { return Err(Error::Fence); }
            Some(parent)
        } else {
            None
        };
        let kind = if parent.is_some() {
            TransactionKind::Restart
        } else {
            TransactionKind::Startup
        };
        let target = self.target(adapter.descriptor, request, routing)?;
        let mut operation = new_operation(id, kind, target, parent);
        operation.native_launch = Some(request.operation);
        if let Some(peer) = peer {
            self.store.begin_replacing_peer(&operation, peer)?;
        } else {
            self.store.begin(&operation)?;
        }
        let result = (|| {
            if let Some(parent) = operation.parent.as_ref() {
                if parent.process.is_some() && parent.status != SeatStatus::Stopped {
                    operation.pending = Some("stop-parent".into());
                    self.store.save(&operation, false)?;
                    self.host
                        .stop(operation.parent.as_ref().ok_or(Error::Fence)?)?;
                    operation.stop_receipt = self.host.stop_receipt();
                    operation.parent.as_mut().ok_or(Error::Fence)?.status = SeatStatus::Stopped;
                    operation.pending = None;
                    self.store.save(&operation, false)?;
                    // Fixed-name per-seat configuration cannot be adopted by a
                    // new generation. Only positively stopped parent resources
                    // colliding with this validated plan are retired, by receipt.
                    let parent = operation.parent.as_ref().ok_or(Error::Fence)?.clone();
                    for resource in parent.resources.iter().filter(|resource| {
                        plan.materialization
                            .iter()
                            .any(|request| request.path == resource.path)
                    }) {
                        if resource.owner != parent.identity
                            || resource.path.root()
                                != granted_root(&parent, resource.kind, self.store.root())
                            || !removable(resource)
                        {
                            return Err(Error::Fence);
                        }
                        operation.pending = Some("cleanup-parent".into());
                        self.store.save(&operation, false)?;
                        if !self.host.remove_owned(resource)? {
                            return Err(Error::Host("parent config cleanup not confirmed"));
                        }
                        operation.preserved.retain(|path| path != &resource.path);
                        operation.pending = None;
                        self.store.save(&operation, false)?;
                    }
                }
            }
            self.launch(adapter, &resolved, &plan, &mut operation)
        })();
        self.finish(operation, result)
    }

    /// New-seat H2 is validated BEFORE H7 staging. Parent and target leases are
    /// acquired together. In-window branch never allocates or spawns a seat.
    pub fn fork(
        &mut self,
        adapter: &Adapter<'_>,
        request: &ForkRequest,
        launch: Option<(&LaunchRequest, Routing)>,
    ) -> Result<OperationRecord, Error> {
        let resolved = resolve_fork(adapter.descriptor, adapter.hooks, request)?;
        let parent = self.store.assert_current(&request.expected_source)?;
        if parent.session.as_ref() != Some(&request.source) || parent.status == SeatStatus::Unknown
        {
            return Err(Error::Fence);
        }
        let (kind, target, prepared) = match request.mode {
            ForkMode::InWindowBranch => {
                if launch.is_some() || parent.status == SeatStatus::Stopped {
                    return Err(Error::Invalid("in-window launch"));
                }
                (TransactionKind::InWindowBranch, parent.clone(), None)
            }
            ForkMode::NewSeatFullSnapshot | ForkMode::NativeNewSeat => {
                let (launch, routing) = launch.ok_or(Error::Invalid("fork launch required"))?;
                if launch.fork.as_deref() != Some(&resolved) {
                    return Err(Error::Fence);
                }
                let launch_resolved =
                    resolve_launch(adapter.descriptor, adapter.hooks, launch, adapter.catalog)?;
                let plan = adapter.hooks.plan.require("H2")?.plan(&launch_resolved)?;
                validate_launch_plan(adapter.descriptor, &launch_resolved, &plan)?;
                let kind = if request.mode == ForkMode::NewSeatFullSnapshot {
                    TransactionKind::NewSeatFullSnapshot
                } else {
                    TransactionKind::NativeNewSeat
                };
                (
                    kind,
                    self.target(adapter.descriptor, launch, routing)?,
                    Some((launch_resolved, plan)),
                )
            }
        };
        let mut operation = new_operation(request.operation_id.clone(), kind, target, Some(parent));
        self.store.begin(&operation)?;
        let result = (|| {
            operation.phase = Phase::F1Stage;
            operation.pending = Some("fork-stage".into());
            self.store.save(&operation, false)?;
            let staged = {
                let mut io = JournaledIo {
                    store: self.store,
                    operation: &mut operation,
                    inner: self.io,
                    descriptor: adapter.descriptor,
                    allowed_requests: if request.mode == ForkMode::NewSeatFullSnapshot {
                        None
                    } else {
                        Some(&[])
                    },
                };
                adapter.hooks.fork.require("H7")?.stage(&resolved, &mut io)
            };
            let staged = match staged {
                Ok(plan) => plan,
                Err(failure) => return Err(Error::Contract(failure.error)),
            };
            validate_native_fork_plan(&resolved, &staged)?;
            if let NativeForkPlan::FullSnapshot { staging, .. } = &staged {
                if staging.resources != operation.resources {
                    return Err(Error::Fence);
                }
            }
            operation.pending = None;
            self.store.save(&operation, false)?;
            match staged {
                NativeForkPlan::InWindow { control } => {
                    // No new-seat registration/spawn phase for an in-window branch.
                    operation.phase = Phase::F1Stage;
                    operation.pending = Some("native-control".into());
                    operation.effect = DeliveryEffect::MayHaveSubmitted;
                    self.store.save(&operation, false)?;
                    operation.effect = operation
                        .effect
                        .retain_floor(self.host.control(&operation.target, &control)?);
                    let binding = Self::capture(self.host, adapter, &operation.target)?;
                    if binding.native_session == request.source.native_session {
                        return Err(Error::Fence);
                    }
                    if let Some(target) = &mut operation.target.physical {
                        target.native_session = Some(binding.native_session.clone());
                    }
                    operation.target.session = Some(binding);
                    operation.target.status = SeatStatus::Starting; // old T2/T3b are invalid for the new SID
                    operation.pending = None;
                    self.commit(&mut operation)
                }
                NativeForkPlan::FullSnapshot { .. } | NativeForkPlan::NativeNewSeat { .. } => {
                    let (resolved, plan) = prepared.as_ref().ok_or(Error::Fence)?;
                    self.launch(adapter, resolved, plan, &mut operation)
                }
            }
        })();
        self.finish(operation, result)
    }

    pub fn teardown(
        &mut self,
        identity: &InstanceIdentity,
        id: OperationId,
    ) -> Result<OperationRecord, Error> {
        let target = self.store.assert_current(identity)?;
        let mut operation = new_operation(id, TransactionKind::Teardown, target, None);
        operation.resources = operation.target.resources.clone();
        self.store.begin(&operation)?;
        let result = (|| {
            if operation.target.process.is_some() && operation.target.status != SeatStatus::Stopped
            {
                operation.pending = Some("stop".into());
                self.store.save(&operation, false)?;
                self.host.stop(&operation.target)?;
                operation.stop_receipt = self.host.stop_receipt();
            }
            operation.target.status = SeatStatus::Stopped;
            operation.pending = None;
            self.cleanup(&mut operation)?;
            self.commit(&mut operation)
        })();
        self.finish(operation, result)
    }

    /// Recovery only compensates; it never replays spawn, materialization,
    /// native control, message paste or submission. Unknown spawn/control stays
    /// fenced for an explicit, evidence-backed operator reconciliation.
    pub fn recover(&mut self, id: &OperationId) -> Result<OperationRecord, Error> {
        let mut operation = self.store.operation(id)?;
        if !matches!(operation.outcome, Outcome::Running | Outcome::NeedsRecovery) {
            return Ok(operation);
        }
        if operation.phase == Phase::F4Commit && operation.pending.is_none() {
            // F4 already committed; a lost F5 receipt is not permission to undo
            // the native branch or stop a successfully committed process.
            operation.phase = Phase::F5Receipt;
            operation.outcome = Outcome::Committed;
            self.store.save(&operation, true)?;
        } else {
            self.compensate(&mut operation)?;
        }
        Ok(operation)
    }

    fn target(
        &self,
        descriptor: &ProviderDescriptor,
        request: &LaunchRequest,
        routing: Routing,
    ) -> Result<SeatRecord, Error> {
        if request.identity.scope != *self.store.scope()
            || request.paths.runtime_root != self.store.root()
            || [&routing.pane, &routing.binding_key, &routing.server_key]
                .iter()
                .any(|v| v.trim().is_empty())
        {
            return Err(Error::Fence);
        }
        Ok(SeatRecord {
            identity: request.identity.clone(),
            provider: ProviderId::new(&request.provider)?,
            native: request.native.clone(),
            cwd: request.paths.cwd.clone(),
            endpoint: self.store.endpoint().into(),
            pane: routing.pane,
            binding_key: routing.binding_key,
            server_key: routing.server_key,
            profile: request.input_profile.clone().unwrap_or_default(),
            evidence_kind: request.evidence_kind,
            status: SeatStatus::Starting,
            process: None,
            physical: None,
            session: None,
            resources: vec![],
            workspace_resources: descriptor
                .teardown
                .resources
                .iter()
                .filter(|policy| {
                    materialization_scope(descriptor, policy.kind)
                        == crate::contract::descriptor::ResourceScope::WorkingDirectory
                        && matches!(
                            policy.disposition,
                            ResourceDisposition::OwnedRemovable
                                | ResourceDisposition::OwnedPreserved
                                | ResourceDisposition::SharedEntry
                        )
                })
                .map(|policy| policy.kind)
                .collect(),
            bootstrap_used: false,
        })
    }

    fn launch(
        &mut self,
        adapter: &Adapter<'_>,
        resolved: &ResolvedLaunch,
        plan: &LaunchPlan,
        operation: &mut OperationRecord,
    ) -> Result<(), Error> {
        operation.phase = Phase::F1Stage;
        operation.pending = Some("materialize".into());
        self.store.save(operation, false)?;
        if !plan.materialization.is_empty() {
            let start = operation.resources.len();
            let result = {
                let mut io = JournaledIo {
                    store: self.store,
                    operation,
                    inner: self.io,
                    descriptor: adapter.descriptor,
                    allowed_requests: Some(&plan.materialization),
                };
                adapter
                    .hooks
                    .materialize
                    .require("H3")?
                    .materialize(&plan.materialization, &mut io)
            };
            let receipt = result.map_err(|failure| Error::Contract(failure.error))?;
            if receipt.resources != operation.resources[start..] {
                return Err(Error::Fence);
            }
            if plan
                .materialization
                .iter()
                .any(|r| !receipt.resources.iter().any(|v| v.path == r.path))
            {
                return Err(Error::Fence);
            }
        }
        operation.target.resources = operation.resources.clone();
        operation.phase = Phase::F2Register;
        operation.pending = None;
        self.store.save(operation, true)?;
        operation.phase = Phase::F3Spawn;
        operation.pending = Some("spawn".into());
        self.store.save(operation, true)?;
        let target = operation.target.clone();
        let store = &mut self.store;
        let mut observe = |observation: &crate::host::transport::SpawnObservation| {
            if observation.directory.owner != target.identity
                || observation.provider != target.provider
                || observation.native != target.native
                || observation.cwd != target.cwd
                || observation.evidence_kind != target.evidence_kind
                || observation.executable != plan.executable
                || !observation.directory.path.starts_with(store.root())
            {
                return Err(Error::Fence);
            }
            operation.spawn_observation = Some(observation.clone());
            store.save(operation, false)
        };
        let spawned = match self.host.spawn_observed(
            adapter.descriptor,
            resolved,
            &target,
            plan,
            &mut observe,
        ) {
            Err(error @ Error::SpawnNotStarted(_)) => {
                operation.pending = None;
                return Err(error);
            }
            result => result?,
        };
        if spawned.process.pid == 0
            || spawned.process.birth_identity.trim().is_empty()
            || spawned.process.executable != plan.executable
            || spawned.process.executable_sha256 != operation.target.native.executable_sha256
            || spawned.endpoint.trim().is_empty()
            || spawned.pane.trim().is_empty()
            || spawned.binding_key.trim().is_empty()
            || (operation.target.evidence_kind == EvidenceKind::Native
                && spawned.physical.is_none())
        {
            return Err(Error::Fence);
        }
        if let Some(target) = &spawned.physical {
            if target.identity() != &operation.target.identity
                || target.provider != operation.target.provider
                || target.native != operation.target.native
                || target.cwd != operation.target.cwd
                || target.evidence_kind != operation.target.evidence_kind
                || target.process.identity != spawned.process
                || target.endpoint.to_str() != Some(spawned.endpoint.as_str())
                || target.pane != spawned.pane
                || target.binding != spawned.binding_key
                || target.native_session.is_some()
                || !target.directory.path.starts_with(self.store.root())
            {
                return Err(Error::Fence);
            }
        }
        operation.target.process = Some(spawned.process);
        operation.target.endpoint = spawned.endpoint;
        operation.target.pane = spawned.pane;
        operation.target.binding_key = spawned.binding_key;
        operation.target.physical = spawned.physical;
        operation.pending = None;
        self.store.save(operation, true)?;
        if adapter.descriptor.session.fresh
            != crate::contract::descriptor::FreshSession::NotApplicable
        {
            let binding = match Self::capture(self.host, adapter, &operation.target) {
                Ok(binding) => binding,
                Err(error)
                    if matches!(
                        operation.kind,
                        TransactionKind::Startup | TransactionKind::Restart
                    ) && deferred(&error, &operation.target) =>
                {
                    // Spawn succeeded. An inconclusive observation must not kill
                    // that process or invent a resume binding. Preserve the
                    // diagnostic regardless of capture codes, host details or
                    // observation-journal state. Launch-store/fencing failures
                    // and fork validation retain their fail-closed behavior.
                    operation.failure = Some(format!("session observation deferred: {error}"));
                    return self.commit(operation);
                }
                Err(error) => return Err(error),
            };
            match resolved.expected_session() {
                ExpectedSession::Preassigned(id) if &binding.native_session != id => {
                    return Err(Error::Fence)
                }
                ExpectedSession::Resume(old) if binding.native_session != old.native_session => {
                    return Err(Error::Fence)
                }
                ExpectedSession::SnapshotTarget {
                    session, backing, ..
                } if &binding.native_session != session
                    || binding.backing != Some(backing.path()) =>
                {
                    return Err(Error::Fence)
                }
                ExpectedSession::CaptureAfterNativeFork { parent }
                    if &binding.native_session == parent =>
                {
                    return Err(Error::Fence)
                }
                ExpectedSession::PreassignedNativeFork { parent, child }
                    if &binding.native_session == parent || &binding.native_session != child =>
                {
                    return Err(Error::Fence)
                }
                _ => {}
            }
            if let Some(target) = &mut operation.target.physical {
                target.native_session = Some(binding.native_session.clone());
            }
            operation.target.session = Some(binding);
        } else if resolved.request().operation != Operation::Fresh {
            return Err(Error::Invalid("session capture required"));
        }
        self.commit(operation)
    }

    fn capture(
        host: &mut dyn LifecycleHost,
        adapter: &Adapter<'_>,
        seat: &SeatRecord,
    ) -> Result<ResumeBinding, Error> {
        let evidence = host.session_evidence(seat)?;
        if evidence.scope.identity != seat.identity
            || evidence.scope.endpoint != seat.endpoint
            || evidence.scope.pane != seat.pane
            || evidence.scope.binding != seat.binding_key
            || evidence.provider != seat.provider
            || evidence.native != seat.native
            || evidence.cwd != seat.cwd
            || evidence.evidence_kind != seat.evidence_kind
        {
            return Err(Error::Fence);
        }
        let binding = adapter.hooks.session.require("H4")?.bind(&evidence)?;
        validate_resume(
            &binding,
            &ResumeExpectation {
                provider: &seat.provider,
                source: &seat.identity,
                cwd: &seat.cwd,
                native: &seat.native,
                evidence_kind: seat.evidence_kind,
                mode: ResumeMode::ExactId,
            },
        )?;
        if binding.evidence_sha256 != evidence.evidence_sha256 || binding.origin != evidence.origin
        {
            return Err(Error::Fence);
        }
        Ok(binding)
    }

    fn commit(&mut self, operation: &mut OperationRecord) -> Result<(), Error> {
        operation.phase = Phase::F4Commit;
        operation.pending = None;
        self.store.save(operation, true)?;
        operation.phase = Phase::F5Receipt;
        operation.outcome = Outcome::Committed;
        self.store.save(operation, true)
    }
    fn finish(
        &mut self,
        mut operation: OperationRecord,
        result: Result<(), Error>,
    ) -> Result<OperationRecord, Error> {
        if let Err(error) = result {
            operation.failure = Some(error.to_string());
            if matches!(error, Error::StopNoEffect(_))
                && operation.kind == TransactionKind::Teardown
                && operation.phase == Phase::F0Preflight
                && operation.pending.as_deref() == Some("stop")
            {
                // No native mutation occurred: retain the live seat and close
                // this attempt, rather than leasing it forever as uncertain.
                operation.pending = None;
                operation.outcome = Outcome::Compensated;
                operation.effect = DeliveryEffect::NoEffect;
                self.store.save(&operation, false)?;
                return Ok(operation);
            }
            // If persistence itself failed, no further host effects are safe.
            if error == Error::Database {
                return Err(error);
            }
            self.compensate(&mut operation)?;
        }
        Ok(operation)
    }
    fn compensate(&mut self, operation: &mut OperationRecord) -> Result<(), Error> {
        operation.outcome = Outcome::NeedsRecovery;
        self.store.save(operation, false)?;
        if operation.pending.as_deref() == Some("spawn") {
            let Some(observation) = operation.spawn_observation.as_ref() else {
                return Ok(());
            };
            if observation.directory.owner != operation.target.identity
                || !observation.directory.path.starts_with(self.store.root())
            {
                return Err(Error::Fence);
            }
            match self.host.reconcile_spawn(&operation.target, observation) {
                Ok(Some(spawned)) => {
                    if spawned.physical.as_ref().is_none_or(|target| {
                        target.identity() != &operation.target.identity
                            || target.process.identity != spawned.process
                            || target.pane != observation.pane
                            || target.binding != observation.binding
                    }) {
                        return Err(Error::Fence);
                    }
                    operation.target.process = Some(spawned.process);
                    operation.target.endpoint = spawned.endpoint;
                    operation.target.pane = spawned.pane;
                    operation.target.binding_key = spawned.binding_key;
                    operation.target.physical = spawned.physical;
                }
                Ok(None) => operation.target.status = SeatStatus::Stopped,
                Err(error) => {
                    operation.recovery_failure = Some(format!("spawn recovery: {error}"));
                    self.store.save(operation, false)?;
                    return Ok(());
                }
            }
            operation.pending = None;
            self.store.save(operation, true)?;
        }
        if matches!(
            operation.pending.as_deref(),
            Some("native-control" | "stop-parent" | "cleanup-parent")
        ) {
            // Cannot infer absence of process/input effects from a missing receipt.
            return Ok(());
        }
        if operation.kind == TransactionKind::InWindowBranch {
            return Ok(());
        }
        if operation.target.process.is_some() && operation.target.status != SeatStatus::Stopped {
            operation.pending = Some("compensating-stop".into());
            self.store.save(operation, true)?;
            if let Err(error) = self.host.stop(&operation.target) {
                operation.recovery_failure = Some(format!("recovery stop: {error}"));
                self.store.save(operation, false)?;
                return Ok(());
            }
        }
        operation.stop_receipt = self.host.stop_receipt();
        operation.target.status = SeatStatus::Stopped;
        operation.pending = None;
        if self.cleanup(operation).is_err() {
            self.store.save(operation, true)?;
            return Ok(());
        }
        operation.outcome = Outcome::Compensated;
        let publish = matches!(
            operation.phase,
            Phase::F2Register | Phase::F3Spawn | Phase::F4Commit | Phase::F5Receipt
        ) || operation.kind == TransactionKind::Teardown;
        self.store.save(operation, publish)
    }
    fn cleanup(&mut self, operation: &mut OperationRecord) -> Result<(), Error> {
        for resource in operation.resources.clone() {
            let removable = resource.owner == operation.target.identity
                && resource.path.root()
                    == granted_root(&operation.target, resource.kind, self.store.root())
                && removable(&resource);
            operation.pending = Some("cleanup".into());
            self.store.save(operation, false)?;
            let removed = removable && self.host.remove_owned(&resource)?;
            if !removed && !operation.preserved.contains(&resource.path) {
                operation.preserved.push(resource.path);
            }
            operation.pending = None;
            self.store.save(operation, false)?;
        }
        Ok(())
    }
}

fn deferred(error: &Error, seat: &SeatRecord) -> bool {
    matches!(error, Error::SessionInspectNotReady | Error::Contract(PENDING_NATIVE_SESSION)) || matches!(error, Error::NativeControl(report)
        if report.metadata.owner == seat.identity
            && report.metadata.operation == Operation::SessionInspect
            && (report.disposition == InjectionDisposition::Unresolved
                || (report.effect_floor == DeliveryEffect::NoEffect
                    && report.persistence == crate::contract::delivery::PersistenceState::Durable
                    && !report.problems.is_empty()
                    && report.problems.iter().all(|problem| problem.code == "input-not-ready"))))
}

impl ProjectionStore {
    /// Observe the exact live generation under the same lease used for native
    /// controls. A deferred read never creates a generation or stops a seat.
    pub fn observe_deferred_session(
        &mut self, host: &mut dyn LifecycleHost, adapter: &Adapter<'_>,
        seat: &SeatRecord, operation: &OperationId,
    ) -> Result<(), Error> {
        let creation = self.creation_receipt(&seat.identity.seat, Some(&seat.identity))?.ok_or(Error::Fence)?;
        if creation.outcome != Outcome::Committed || creation.target.identity != seat.identity
            || self.assert_current(&seat.identity)? != *seat || seat.session.is_some()
            || !matches!(seat.status, SeatStatus::Ready | SeatStatus::Starting) {
            return Err(Error::Fence);
        }
        self.begin_observation(&seat.identity, operation)?;
        let binding = match Lifecycle::capture(host, adapter, seat) {
            Ok(binding) if creation.native_launch != Some(Operation::Resume)
                || creation.parent.as_ref().and_then(|p| p.session.as_ref())
                    .is_some_and(|prior| prior.native_session == binding.native_session) => Some(binding),
            Err(error) if deferred(&error, seat) => None,
            other => {
                self.finish_observation(&seat.identity, operation)?;
                return Err(other.err().unwrap_or(Error::Fence));
            }
        };
        self.end_observation(&seat.identity, operation, false, binding)
    }
}

fn new_operation(
    id: OperationId,
    kind: TransactionKind,
    target: SeatRecord,
    parent: Option<SeatRecord>,
) -> OperationRecord {
    let preserved = if kind == TransactionKind::Restart {
        parent
            .as_ref()
            .map(|p| p.resources.iter().map(|r| r.path.clone()).collect())
            .unwrap_or_default()
    } else {
        vec![]
    };
    OperationRecord {
        id,
        kind,
        target,
        parent,
        phase: Phase::F0Preflight,
        pending: None,
        spawn_observation: None,
        native_launch: None,
        resources: vec![],
        effect: DeliveryEffect::NoEffect,
        outcome: Outcome::Running,
        preserved,
        failure: None,
        recovery_failure: None,
        stop_receipt: None,
    }
}

fn granted_root<'a>(
    seat: &'a SeatRecord,
    kind: ResourceKind,
    runtime: &'a std::path::Path,
) -> &'a std::path::Path {
    if seat.workspace_resources.contains(&kind) {
        &seat.cwd.path
    } else {
        runtime
    }
}

/// An exclusively created owned file, or this seat's entry in a shared file.
/// The entry is addressed by its owner's key, so even a may-have-written merge
/// is removed without touching anything else in the file.
fn removable(resource: &OwnedResourceReceipt) -> bool {
    match resource.disposition {
        ResourceDisposition::OwnedRemovable => {
            resource.exclusive
                && matches!(resource.write_effect, ResourceWriteEffect::Written { .. })
                && !matches!(
                    resource.kind,
                    ResourceKind::SessionBacking
                        | ResourceKind::GlobalSettings
                        | ResourceKind::NativeDatabase
                )
        }
        ResourceDisposition::SharedEntry => resource.kind == ResourceKind::McpConfig,
        _ => false,
    }
}

/// Interposes at the *actual* owned-I/O boundary. Even an H3/H7 error with an
/// empty receipt cannot erase effects already journaled through this port.
struct JournaledIo<'a> {
    store: &'a mut dyn SeatAuthority,
    operation: &'a mut OperationRecord,
    inner: &'a mut dyn OwnedIo,
    descriptor: &'a ProviderDescriptor,
    allowed_requests: Option<&'a [OwnedResourceRequest]>,
}
impl JournaledIo<'_> {
    fn journal(
        &mut self,
        request: &OwnedResourceRequest,
        shared: bool,
    ) -> Result<OwnedResourceReceipt, PartialFailure> {
        let fail = |error| PartialFailure {
            error,
            receipt: MaterializeReceipt { resources: vec![] },
        };
        let disposition = self
            .descriptor
            .teardown
            .resources
            .iter()
            .find(|p| p.kind == request.kind)
            .map(|p| p.disposition);
        if request.owner != self.operation.target.identity
            || request.path.root()
                != granted_root(&self.operation.target, request.kind, self.store.root())
            || (self
                .operation
                .target
                .workspace_resources
                .contains(&request.kind)
                != (materialization_scope(self.descriptor, request.kind)
                    == crate::contract::descriptor::ResourceScope::WorkingDirectory))
            || if shared {
                disposition != Some(ResourceDisposition::SharedEntry)
            } else {
                !matches!(
                    disposition,
                    Some(ResourceDisposition::OwnedRemovable | ResourceDisposition::OwnedPreserved)
                )
            }
            || matches!(
                request.kind,
                ResourceKind::GlobalSettings | ResourceKind::NativeDatabase
            )
            || self
                .operation
                .resources
                .iter()
                .any(|r| r.path == request.path)
        {
            return Err(fail(ContractError::Mismatch("owned materialization grant")));
        }
        if self
            .allowed_requests
            .is_some_and(|allowed| !allowed.contains(request))
        {
            return Err(fail(ContractError::Mismatch("unplanned materialization")));
        }
        let index = self.operation.resources.len();
        self.operation.resources.push(OwnedResourceReceipt {
            path: request.path.clone(),
            owner: request.owner.clone(),
            operation: self.operation.id.clone(),
            kind: request.kind,
            disposition: disposition.unwrap_or(ResourceDisposition::Forbidden),
            write_effect: ResourceWriteEffect::MayHaveWritten,
            exclusive: false,
            creation_identity: None,
        });
        self.store
            .save(self.operation, false)
            .map_err(|_| fail(ContractError::Invalid("journal unavailable")))?;
        let result = if shared {
            self.inner.merge_shared_entry(request)
        } else {
            self.inner.create_exclusive(request)
        };
        match &result {
            Ok(receipt) => {
                if receipt.path != request.path
                    || receipt.owner != request.owner
                    || receipt.operation != self.operation.id
                    || receipt.kind != request.kind
                    || Some(receipt.disposition) != disposition
                    || receipt.exclusive == shared
                    || !matches!(receipt.write_effect, ResourceWriteEffect::Written { .. })
                {
                    return Err(fail(ContractError::Mismatch("owned write receipt")));
                }
                self.operation.resources[index] = receipt.clone();
            }
            Err(failure) => {
                if let Some(receipt) = failure.receipt.resources.iter().find(|r| {
                    r.path == request.path
                        && r.owner == request.owner
                        && r.operation == self.operation.id
                        && r.kind == request.kind
                        && Some(r.disposition) == disposition
                }) {
                    self.operation.resources[index] = receipt.clone();
                }
            }
        }
        self.store
            .save(self.operation, false)
            .map_err(|_| fail(ContractError::Invalid("journal unavailable after write")))?;
        result
    }
}
impl OwnedIo for JournaledIo<'_> {
    fn create_exclusive(
        &mut self,
        request: &OwnedResourceRequest,
    ) -> Result<OwnedResourceReceipt, PartialFailure> {
        self.journal(request, false)
    }
    fn merge_shared_entry(
        &mut self,
        request: &OwnedResourceRequest,
    ) -> Result<OwnedResourceReceipt, PartialFailure> {
        self.journal(request, true)
    }
    fn read_bound_session(
        &mut self,
        binding: &ResumeBinding,
        bounds: ReadBounds,
    ) -> Result<ReadOutput, ReadFailure> {
        bounds.validate().map_err(ReadFailure::Error)?;
        if self
            .operation
            .parent
            .as_ref()
            .and_then(|p| p.session.as_ref())
            != Some(binding)
        {
            return Err(ReadFailure::Error(ContractError::Mismatch(
                "session read grant",
            )));
        }
        self.inner.read_bound_session(binding, bounds)
    }
    fn validate_configuration(
        &mut self,
        request: &OwnedValidationRequest,
    ) -> Result<ReadOutput, ReadFailure> {
        request.bounds.validate().map_err(ReadFailure::Error)?;
        if !self.operation.resources.contains(&request.resource) {
            return Err(ReadFailure::Error(ContractError::Mismatch(
                "configuration grant",
            )));
        }
        self.inner.validate_configuration(request)
    }
}
