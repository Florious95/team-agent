//! Provider-neutral K2/K3 bridge. This owns no queue, retry scheduler, native
//! grammar or credentials. Input evidence comes from the registered contract;
//! absent protocol/profile evidence is a refusal, never synthetic readiness.
use std::path::PathBuf;
use std::time::Duration;

use super::{lifecycle::*, store::{SeatRecord, StopReceipt}, supervisor::*, Error};
use crate::contract::{
    delivery::*, descriptor::*, fork::NativeControl, hooks::*, plan::*, session::{CaptureOrigin, PENDING_NATIVE_SESSION},
    types::*,
};
use crate::host::{
    clock::Clock,
    command::RealCommandRunner,
    digest, digest_hex,
    files::{DirectoryReceipt, ScopedDirectory},
    materialize::remove_quiescent,
    process::ProcessState,
    tmux::{CloseReceipt, HostLimits, SharedTmux, TmuxHost},
    transport::*,
    HostError,
};
use crate::runtime::{delivery::*, journal::FileJournal, probes::*};

pub struct Registration<'a> {
    pub descriptor: &'a ProviderDescriptor,
    pub hooks: &'a ProviderHooks<'a>,
    pub controls: &'a [ControlDefinition],
    pub startup: Option<&'a StartupDefinition>,
    pub session_panel: Option<&'a crate::runtime::native_panel::SessionPanelPolicy>,
}
pub struct PhysicalSettings {
    pub tmux: PathBuf,
    pub limits: HostLimits,
    pub action_budget: Duration,
    pub freshness: Duration,
    pub journal_bytes: usize,
}
/// One operation context. The shared store still owns lifecycle/outbox leases.
/// A reopened context does not refresh old protocol evidence or reset bootstrap.
pub struct PhysicalRuntime<'a> {
    registration: Registration<'a>,
    settings: PhysicalSettings,
    operation: OperationId,
    clock: &'a dyn Clock,
    budget_end: Option<Duration>,
    quiescent: Option<SeatRecord>,
    explicit_session: Option<crate::contract::session::NativeSessionId>,
    startup_consent: Option<StartupConsent>,
    /// Diagnostic build provenance; never gates delivery or native controls.
    pub executing_candidate: Option<Digest>,
    stop_receipt: Option<StopReceipt>,
    pub evidence: Vec<CapabilityEvidence>,
    pub protocol: Option<ProtocolSnapshot>,
    pub bootstrap: Option<&'a mut dyn BootstrapCommit>,
    /// Framework-supplied exact prompt, checked against the owned H3 receipt.
    /// RuntimeBridge carries it in the first business packet, not as a system role.
    pub initial_prompt: Option<String>,
    /// Supplied only by the owning root's verified workspace topology.
    /// None preserves historical private-host behavior, including old receipts.
    pub workspace_tmux: Option<SharedTmux>,
}
fn host_error(error: HostError) -> Error {
    if error.metadata.is_some() || error.process.is_some() {
        Error::HostDiagnostic(error)
    } else {
        Error::Host(error.operation)
    }
}
fn relay_receipt(
    dir: &ScopedDirectory, seat: &SeatRecord, binding: &str, pid: u32,
) -> Result<Option<serde_json::Value>, Error> {
    let Ok(bytes) = dir.read_file("relay-session", 64 * 1024) else { return Ok(None) };
    if bytes.is_empty() { return Ok(None); }
    let receipt: serde_json::Value = serde_json::from_slice(&bytes)?;
    if receipt["pid"] != pid || receipt["binding"] != binding || receipt["cwd"] != serde_json::json!(seat.cwd.path) {
        return Err(Error::Fence);
    }
    if let Some(reason) = receipt["error"].as_str() {
        if reason.len() > 2048 || reason.chars().any(char::is_control) {
            return Err(Error::Fence);
        }
        return Err(Error::StartupTimeout(format!("structured session failed: {reason}")));
    }
    Ok(Some(receipt))
}
fn confirm_close(receipt: CloseReceipt, shared: bool) -> Result<(), Error> {
    if receipt.shared_endpoint == shared
        && receipt.pane_close.outcome == StepOutcome::Confirmed
        && receipt.native == ProcessState::Exited
        && receipt.socket_cleanup.outcome == StepOutcome::Confirmed
        && receipt.socket_cleanup.error.is_none()
        && (shared || !receipt.socket_preserved)
    {
        Ok(())
    } else {
        Err(Error::NativeClose(Box::new(receipt)))
    }
}
impl<'a> PhysicalRuntime<'a> {
    pub fn new(
        registration: Registration<'a>,
        settings: PhysicalSettings,
        operation: OperationId,
        clock: &'a dyn Clock,
    ) -> Result<Self, Error> {
        require_absolute(&settings.tmux, "tmux executable")?;
        if settings.action_budget.is_zero()
            || settings.freshness.is_zero()
            || settings.journal_bytes == 0
        {
            return Err(Error::Invalid("physical runtime bounds"));
        }
        Ok(Self {
            registration,
            settings,
            operation,
            clock,
            budget_end: None,
            quiescent: None,
            explicit_session: None,
            startup_consent: None,
            executing_candidate: None,
            stop_receipt: None,
            evidence: vec![],
            protocol: None,
            bootstrap: None,
            initial_prompt: None,
            workspace_tmux: None,
        })
    }
    /// Fresh T1/T2 plus independently supplied protocol facts. Capturing a pane
    /// never upgrades server writes into a native client binding.
    pub fn readiness(&self, seat: &SeatRecord) -> Result<ReadinessSample, Error> {
        let target = self.target(seat)?;
        let (pane, _) = self.surface(seat)?;
        let protocol = self.protocol.clone().unwrap_or_else(|| {
            collect_protocol(
                target,
                &seat.identity.instance,
                &seat.server_key,
                &[],
                self.clock.now(),
                self.settings.freshness,
            )
        });
        Ok(ReadinessSample {
            process: collect_process(target, self.clock, self.settings.freshness),
            pane,
            binding: protocol.binding,
            server: protocol.server,
            minimum_sequence: 0,
            now: self.clock.now(),
        })
    }
    /// One fresh H6 reading of the seat's own pane plus a digest of the
    /// captured text, so a caller can tell a changing frame from a still one.
    /// Read-only: no key, lease or delivery readiness comes from it.
    pub fn surface(
        &self,
        seat: &SeatRecord,
    ) -> Result<(crate::contract::probe::Probe<crate::contract::probe::PaneReadyEvidence>, Digest), Error> {
        self.surface_scoped(seat, false)
    }

    fn surface_scoped(&self, seat: &SeatRecord, stop: bool) -> Result<(crate::contract::probe::Probe<crate::contract::probe::PaneReadyEvidence>, Digest), Error> {
        let target = self.target(seat)?;
        if crate::providers::owned_relay_worker(target.provider.as_str()) {
            return Err(Error::Invalid("structured channel has no terminal surface"));
        }
        let deadline = self.deadline()?;
        let mut host = self.reopen_scoped(target, deadline, stop)?;
        let capture = host
            .capture(target, self.clock, deadline, self.settings.freshness)
            .map_err(host_error)?;
        let frame = CaptureFrame {
            scope: capture.scope,
            text: if capture.mode == crate::host::transport::PaneMode::Normal {
                capture.text
            } else {
                String::new()
            },
            cwd: Some(target.cwd.path.clone()), input: None,
            baseline: None,
            profile_id: seat.profile.clone(),
            operation: Operation::OrdinarySend,
            message: None,
            attempt: None,
            after_step: None,
            paste_latch: PasteLatch::NeverSeen,
        };
        let interaction = self
            .registration
            .hooks
            .interaction
            .require("H6 Interaction")?;
        Ok((collect_pane(&frame, *interaction), digest(frame.text.as_bytes())))
    }
    /// Current registry capture, not a server-side tools/list inference. The
    /// caller serializes this with its seat lifecycle/outbox owner.
    pub fn client_binding(
        &mut self,
        seat: &SeatRecord,
        panel: &crate::runtime::native_panel::NativePanelPolicy,
    ) -> Result<crate::contract::probe::Probe<crate::contract::probe::ClientBindingEvidence>, Error>
    {
        let target = self.target(seat)?.clone();
        let policy = self.policy(&target, &seat.profile, Operation::ToolInspect)?;
        if panel.profile_id != seat.profile
            || panel.server_key != seat.server_key
            || panel.policy_sha256 != policy.profile().policy_sha256
        {
            return Err(Error::Fence);
        }
        if self.control(seat, &NativeControl::InspectTools)? != DeliveryEffect::Submitted {
            return Err(Error::Host("native registry control unconfirmed"));
        }
        let deadline = self.deadline()?;
        let mut host = self.reopen(&target, deadline)?;
        let mut journal = FileJournal::new(
            ScopedDirectory::reopen(target.directory.clone()).map_err(host_error)?,
            self.settings.journal_bytes,
        )
        .map_err(host_error)?;
        crate::runtime::native_panel::capture_and_close(
            &mut host,
            crate::runtime::native_panel::PanelRequest {
                target: &target,
                interaction: *self
                    .registration
                    .hooks
                    .interaction
                    .require("H6 Interaction")?,
                policy: panel,
                operation: &self.operation,
                clock: self.clock,
                deadline,
                freshness: self.settings.freshness,
            },
            &mut journal,
        )
        .map_err(host_error)
    }
    fn startup_if_present(&mut self, seat: &SeatRecord) -> Result<(), Error> {
        let Some(definition) = self.registration.startup else { return Ok(()); };
        let target = self.target(seat)?.clone();
        let deadline = self.deadline()?;
        let mut host = self.reopen(&target, deadline)?;
        let capture = host.capture(&target, self.clock, deadline, self.settings.freshness).map_err(host_error)?;
        if capture.mode != PaneMode::Normal { return Ok(()); }
        let frame = CaptureFrame { scope: capture.scope, text: capture.text,
            cwd: Some(target.cwd.path.clone()), input: None, baseline: None,
            profile_id: definition.profile_id.into(), operation: Operation::StartupBypassAck,
            message: None, attempt: None, after_step: None, paste_latch: PasteLatch::NeverSeen };
        let observed = self.registration.hooks.interaction.require("H6 startup")?.interpret(&frame);
        if observed.scope != frame.scope { return Err(Error::Fence); }
        if observed.surface != InputSurface::StartupRiskWarning || observed.predicate.as_deref() != Some(definition.predicate) { return Ok(()); }
        // Take once, before any physical action. No repeated consent on timeout.
        let consent = self.startup_consent.take().ok_or(Error::Invalid("startup consent not authorized or already consumed"))?;
        let input = PreparedInput::startup(self.operation.clone(), &consent, definition)?;
        let policy = self.policy(&target, definition.profile_id, Operation::StartupBypassAck)?;
        let attempt = AttemptId::new(format!("startup-{}", self.operation.as_str()))?;
        let protocol = collect_protocol(&target, &seat.identity.instance, &seat.server_key, &[], self.clock.now(), self.settings.freshness);
        let mut journal = FileJournal::new(ScopedDirectory::reopen(target.directory.clone()).map_err(host_error)?, self.settings.journal_bytes).map_err(host_error)?;
        let report = inject_with_contract(&mut host, InjectionRequest {
            target: &target, input: &input, attempt: &attempt, operation: Operation::StartupBypassAck,
            policy: &policy, protocol: &protocol, protocol_requirement: ProtocolRequirement::ServerAndClientBinding,
            server_key: &seat.server_key, deadline, freshness: self.settings.freshness, bootstrap: None, lane: None,
        }, &mut journal, None, self.clock);
        if report.persistence != PersistenceState::Durable || !report.problems.is_empty()
            || report.disposition != InjectionDisposition::StartupCleared
        { return Err(Error::NativeControl(Box::new(report))); }
        Ok(())
    }
    pub fn cap_budget(&mut self, budget: Duration) -> Result<(), Error> {
        let end = self.clock.now().checked_add(budget).ok_or(Error::Invalid("physical deadline"))?;
        self.budget_end = Some(self.budget_end.map_or(end, |old| old.min(end)));
        Ok(())
    }
    fn deadline(&self) -> Result<Duration, Error> {
        let end = self.clock.now().checked_add(self.settings.action_budget)
            .ok_or(Error::Invalid("physical deadline"))?;
        Ok(self.budget_end.map_or(end, |budget| budget.min(end)))
    }
    fn target<'b>(&self, seat: &'b SeatRecord) -> Result<&'b TargetReceipt, Error> {
        let target = seat.physical_target()?;
        if seat.provider.as_str() != self.registration.descriptor.identity.id {
            return Err(Error::Fence);
        }
        Ok(target)
    }
    fn reopen(
        &self,
        target: &TargetReceipt,
        deadline: Duration,
    ) -> Result<TmuxHost<RealCommandRunner>, Error> {
        self.reopen_scoped(target, deadline, false)
    }
    fn reopen_scoped(&self, target: &TargetReceipt, deadline: Duration, stop: bool) -> Result<TmuxHost<RealCommandRunner>, Error> {
        TmuxHost::restore_scoped(
            target.clone(),
            self.settings.tmux.clone(),
            self.settings.limits,
            RealCommandRunner::default(),
            self.clock,
            deadline,
            stop,
        )
        .map_err(host_error)
    }
    // A native option refusal can precede both image capture and relay-open.
    // Accept only an error from this generation, never readiness or authority.
    fn relay_refusal(
        &self, seat: &SeatRecord, directory: &DirectoryReceipt, binding: &str, deadline: Duration,
    ) -> Option<Error> {
        if !crate::providers::owned_relay_worker(seat.provider.as_str()) || directory.owner != seat.identity {
            return None;
        }
        let dir = ScopedDirectory::reopen(directory.clone()).ok()?;
        let native: serde_json::Value = serde_json::from_slice(&dir.read_file("relay-native", 4096).ok()?).ok()?;
        let pid = u32::try_from(native["pid"].as_u64()?).ok()?;
        if pid == 0 || seat.process.as_ref().is_some_and(|p| p.pid != pid) { return None; }
        let end = deadline.min(self.clock.now().saturating_add(Duration::from_millis(500)));
        loop {
            match relay_receipt(&dir, seat, binding, pid) {
                Err(error @ Error::StartupTimeout(_)) => return Some(error),
                Ok(None) if self.clock.now() < end => self.clock.sleep(
                    self.settings.limits.poll_interval.min(end.saturating_sub(self.clock.now()))),
                _ => return None,
            }
        }
    }
    fn policy(
        &self,
        target: &TargetReceipt,
        profile: &str,
        operation: Operation,
    ) -> Result<ResolvedSubmitPolicy<'_>, Error> {
        let mut matching = self.evidence.iter().filter(|e| {
            e.provider == target.provider
                && e.native == target.native
                && e.profile_id == profile
                && e.operation == operation
                && e.channel == Channel::Tmux
                && e.kind == target.evidence_kind
        });
        let evidence = matching
            .next()
            .ok_or(Error::Invalid("input evidence missing"))?;
        if matching.next().is_some() {
            return Err(Error::Invalid("ambiguous input evidence"));
        }
        Ok(resolve_submit_policy(
            self.registration.descriptor,
            self.registration.hooks,
            &PolicyRequest {
                provider: target.provider.as_str(),
                native: &target.native,
                profile_id: profile,
                operation,
                channel: Channel::Tmux,
                evidence,
                required_evidence_kind: target.evidence_kind,
                candidate_sha256: target.candidate_sha256,
            },
        )?)
    }

    fn wait_for_exit_composer(
        &self, target: &TargetReceipt, profile: &str, deadline: Duration,
    ) -> Result<(), Error> {
        // Track only the last declined frame and its journal attempt number.
        let mut declined = None;
        let mut reason = loop {
            if crate::host::process::sample_process(&target.process) == ProcessState::Exited { return Ok(()); }
            if self.clock.now() >= deadline { break "graceful exit composer not ready".to_owned(); }
            match self.poll_exit_composer(target, profile, deadline, &mut declined) {
                Ok(true) => return Ok(()),
                Ok(false) => self.clock.sleep(self.settings.limits.poll_interval.min(deadline.saturating_sub(self.clock.now()))),
                Err(error) => break format!("graceful exit read-only preflight: {error}"),
            }
        };
        if declined.is_some() { reason.push_str("; Escape sent to decline a command approval"); }
        Err(Error::StopNoEffect(reason))
    }

    /// A decline is independent of the guarded exit attempt. Only a fresh
    /// ready composer can hand control back to the exit executor.
    fn poll_exit_composer(
        &self, target: &TargetReceipt, profile: &str, deadline: Duration,
        declined: &mut Option<(Digest, u64)>,
    ) -> Result<bool, Error> {
        use crate::runtime::journal::{AttemptJournal, AttemptMetadata, Correlation, JournalKind, JournalRecord};

        let mut host = self.reopen_scoped(target, deadline, true)?;
        let interaction = self.registration.hooks.interaction.require("H6 Interaction")?;
        let observe = |host: &mut dyn PhysicalTransport| -> Result<_, Error> {
            let capture = host.capture(target, self.clock, deadline, self.settings.freshness).map_err(host_error)?;
            if capture.mode != PaneMode::Normal { return Ok((false, None)); }
            let frame = CaptureFrame {
                scope: capture.scope, text: capture.text, cwd: Some(target.cwd.path.clone()),
                input: None, baseline: None, profile_id: profile.into(), operation: Operation::Stop,
                message: None, attempt: None, after_step: None, paste_latch: PasteLatch::NeverSeen,
            };
            let observed = interaction.interpret(&frame);
            if observed.scope != frame.scope { return Ok((false, None)); }
            let approval = (observed.surface == InputSurface::ShellOrUnknown
                && observed.predicate.as_deref() == Some("codex-command-approval"))
                .then(|| (digest(frame.text.as_bytes()), frame.scope.sequence))
                .filter(|(hash, _)| !declined.is_some_and(|(last, _)| last == *hash));
            Ok((observed.surface == InputSurface::ComposerReady, approval))
        };
        let (ready, approval) = observe(&mut host)?;
        if approval.is_none() { return Ok(ready); }
        let _lane = match host.acquire_lane(target) {
            Ok(lane) => lane,
            Err(error) if error.kind == crate::host::HostErrorKind::Conflict => return Ok(false),
            Err(error) => return Err(host_error(error)),
        };
        let (_, Some((hash, sequence))) = observe(&mut host)? else { return Ok(false); };
        let policy = self.policy(target, profile, Operation::Stop)?;
        let number = declined.map_or(1, |(_, n)| n + 1);
        let mut journal = FileJournal::new(
            ScopedDirectory::reopen(target.directory.clone()).map_err(host_error)?,
            self.settings.journal_bytes,
        ).map_err(host_error)?;
        journal.begin(&AttemptMetadata {
            owner: target.identity().clone(),
            attempt: AttemptId::new(format!("approval-{}-{number}", self.operation.as_str()))?,
            correlation: Correlation::NativeControl(self.operation.clone()), operation: Operation::Stop,
            policy_sha256: policy.profile().policy_sha256, payload_sha256: digest(&[]), payload_bytes: 0,
        }).map_err(host_error)?;
        let record = |kind, ordinal, outcome| JournalRecord {
            kind, ordinal, at: self.clock.now(), effect: DeliveryEffect::NoEffect, step: None, outcome,
            sequence: Some(sequence), surface: Some(InputSurface::ShellOrUnknown),
            code: Some("command-approval-escape-once"), control_paste: None,
        };
        journal.append(&record(JournalKind::ActionIntent, 0, None)).map_err(host_error)?;
        let action = host.key(target, PhysicalKey::Escape, self.clock, deadline);
        if action.outcome != StepOutcome::NoEffect { *declined = Some((hash, number)); }
        journal.append(&record(JournalKind::ActionResult, 1, Some(action.outcome))).map_err(host_error)?;
        if action.outcome == StepOutcome::NoEffect {
            return Err(action.error.map(host_error).unwrap_or(Error::Host("command approval Escape refused")));
        }
        journal.append(&record(JournalKind::Complete, 2, None)).map_err(host_error)?;
        Ok(false)
    }
}
impl LifecycleHost for PhysicalRuntime<'_> {
    fn spawn(
        &mut self,
        descriptor: &ProviderDescriptor,
        resolved: &ResolvedLaunch,
        seat: &SeatRecord,
        plan: &LaunchPlan,
    ) -> Result<SpawnedProcess, Error> {
        self.spawn_observed(descriptor, resolved, seat, plan, &mut |_| Ok(()))
    }
    fn spawn_observed(
        &mut self,
        descriptor: &ProviderDescriptor,
        resolved: &ResolvedLaunch,
        seat: &SeatRecord,
        plan: &LaunchPlan,
        observe: &mut dyn FnMut(&crate::host::transport::SpawnObservation) -> Result<(), Error>,
    ) -> Result<SpawnedProcess, Error> {
        if descriptor != self.registration.descriptor
            || resolved.request().identity != seat.identity
            || resolved.provider() != &seat.provider
            || resolved.request().native != seat.native
            || resolved.request().paths.cwd != seat.cwd
        {
            return Err(Error::Fence);
        }
        // All descriptor/plan admission precedes even the private directory create.
        validate_launch_plan(descriptor, resolved, plan)?;
        if self.registration.startup.is_some() && resolved.request().bypass {
            self.startup_consent = Some(StartupConsent::from_launch(resolved)?);
        }
        if matches!(plan.expected_session, ExpectedSession::PendingAllocation) {
            return Err(Error::Invalid("native session allocation required"));
        }
        let key = serde_json::to_vec(&seat.identity)?;
        let name = format!("native-{}", &digest_hex(digest(&key))[..24]);
        let directory = ScopedDirectory::create(
            &resolved.request().paths.runtime_root.join(name),
            seat.identity.clone(),
        )
        .map_err(host_error)?;
        let mut host = match self.workspace_tmux.clone() {
            Some(shared) => TmuxHost::new_shared(directory, self.settings.tmux.clone(),
                self.settings.limits, RealCommandRunner::default(), shared),
            None => TmuxHost::new(directory, self.settings.tmux.clone(),
                self.settings.limits, RealCommandRunner::default()),
        }.map_err(host_error)?;
        let mut observation_error = None;
        let mut binding = None;
        let deadline = self.deadline()?;
        let spawned = host.spawn_owned_observed(
            descriptor,
            resolved,
            plan,
            &MaterializeReceipt {
                resources: seat.resources.clone(),
            },
            self.clock,
            deadline,
            &mut |receipt| {
                binding = Some(receipt.binding.clone());
                observe(receipt).map_err(|error| {
                    observation_error = Some(error);
                    HostError::new("spawn observation persistence", crate::host::HostErrorKind::Unknown)
                })
            },
        );
        if let Some(error) = observation_error { return Err(error); }
        // Only the host's positive no-spawn receipt permits compensation.
        // Missing/partial process effects remain pending+fenced.
        if let Some(error) = spawned.problem {
            return Err(if !spawned.may_have_spawned && spawned.target.is_none() && spawned.pane.is_none() {
                Error::SpawnNotStarted(error)
            } else {
                binding.and_then(|key| self.relay_refusal(seat, host.directory().receipt(), &key, deadline))
                    .unwrap_or_else(|| host_error(error))
            });
        }
        let target = spawned
            .target
            .ok_or(Error::Host("spawn target not observed"))?;
        if descriptor.session.fresh == FreshSession::Preassigned {
            self.explicit_session = match &plan.expected_session {
                ExpectedSession::Preassigned(id) => Some(id.clone()),
                ExpectedSession::Resume(binding) => Some(binding.native_session.clone()),
                ExpectedSession::PreassignedNativeFork { child, .. } => Some(child.clone()),
                _ => return Err(Error::Invalid("explicit session launch receipt")),
            };
        }
        Ok(SpawnedProcess {
            process: target.process.identity.clone(),
            endpoint: target
                .endpoint
                .to_str()
                .ok_or(Error::Invalid("endpoint utf8"))?
                .into(),
            pane: target.pane.clone(),
            binding_key: target.binding.clone(),
            physical: Some(target),
        })
    }
    fn reconcile_spawn(
        &mut self, seat: &SeatRecord, observation: &crate::host::transport::SpawnObservation,
    ) -> Result<Option<SpawnedProcess>, Error> {
        if observation.directory.owner != seat.identity || observation.provider != seat.provider
            || observation.native != seat.native || observation.cwd != seat.cwd
            || observation.evidence_kind != seat.evidence_kind {
            return Err(Error::Fence);
        }
        let target = TmuxHost::recover_spawn(observation, self.settings.tmux.clone(), self.settings.limits,
            RealCommandRunner::default(), self.clock, self.deadline()?).map_err(host_error)?;
        Ok(target.map(|target| SpawnedProcess {
            process: target.process.identity.clone(), endpoint: target.endpoint.to_string_lossy().into_owned(),
            pane: target.pane.clone(), binding_key: target.binding.clone(), physical: Some(target),
        }))
    }
    fn stop_receipt(&self) -> Option<StopReceipt> { self.stop_receipt.clone() }
    fn stop(&mut self, seat: &SeatRecord) -> Result<(), Error> {
        self.stop_receipt = None;
        let target = self.target(seat)?.clone();
        let deadline = self.deadline()?;
        // A dead shared server need not be reopened to retire its absent native
        // process. Stale sockets require a bounded, no-autostart server probe;
        // unknown process/server observations retain the fail-closed path.
        if target.shared_endpoint && target.evidence_kind == EvidenceKind::Native
            && matches!(crate::host::process::sample_process(&target.process),
                ProcessState::Exited | ProcessState::Replaced)
        {
            let absent = if crate::host::tmux::shared_endpoint_replaced(&target.endpoint,
                (target.socket_device, target.socket_inode)).map_err(host_error)? {
                Some("receipt_close_replaced_shared_endpoint")
            } else if crate::host::tmux::shared_server_absent(&self.settings.tmux, &target.endpoint,
                &mut RealCommandRunner::default(), deadline.saturating_sub(self.clock.now()),
                self.settings.limits.command_output).map_err(host_error)? {
                Some("receipt_close_absent_shared_endpoint")
            } else {
                match self.reopen_scoped(&target, deadline, true) {
                    // Directory/socket ownership fences passed before this
                    // exact query. Never close the shared server or its leader.
                    Err(Error::HostDiagnostic(error)) if error.kind == crate::host::HostErrorKind::PaneAbsent =>
                        Some("receipt_close_absent_shared_pane"),
                    Ok(_) => None,
                    Err(error) => return Err(error),
                }
            };
            if let Some(method) = absent {
                self.stop_receipt = Some(StopReceipt {
                    method: method.into(), owned_process_absent: true, owned_target_replaced: false,
                });
                self.quiescent = Some(seat.clone());
                return Ok(());
            }
        }
        if self.registration.controls.iter().any(|definition| definition.profile_id == seat.profile && definition.kind == ControlKind::Exit) {
            self.wait_for_exit_composer(&target, &seat.profile, deadline)?;
            let result = if crate::host::process::sample_process(&target.process) == ProcessState::Exited {
                Ok(DeliveryEffect::NoEffect)
            } else {
                // The exit executor shares the original stop deadline.
                let previous = self.budget_end.replace(deadline);
                let result = self.control(seat, &NativeControl::Exit);
                self.budget_end = previous;
                result
            };
            // A graceful native exit ends terminal observation. Do not confuse
            // its capture failure with business acceptance, or fall back to kill
            // on a still-live/unknown/replaced process. Close only the dead pane.
            let action = match &result {
                Ok(DeliveryEffect::Submitted) => StepOutcome::Confirmed,
                Err(Error::NativeControl(report)) if report.counts.initial.confirmed == 1 => StepOutcome::Confirmed,
                Err(Error::NativeControl(report)) if report.counts.initial.uncertain == 1 => StepOutcome::MayHaveOccurred,
                _ => StepOutcome::NoEffect,
            };
            let native = crate::host::tmux::observe_native_exit(action, self.clock, deadline,
                self.settings.limits.poll_interval, || crate::host::process::sample_process(&target.process));
            if native != ProcessState::Exited {
                result?;
                return Err(Error::Host("graceful native exit not observed"));
            }
        }
        let mut host = self.reopen_scoped(&target, deadline, true)?;
        let receipt = host.close_owned_pane(&target, self.clock, deadline);
        confirm_close(receipt, target.shared_endpoint)?;
        if crate::providers::owned_relay_worker(target.provider.as_str()) {
            let receipt: serde_json::Value = serde_json::from_slice(
                &std::fs::read(target.directory.path.join("relay-native")).map_err(|_| Error::Fence)?,
            )?;
            let socket =
                std::path::Path::new(receipt["marker"]["socket"].as_str().ok_or(Error::Fence)?);
            while !std::fs::symlink_metadata(socket)
                .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
            {
                if self.clock.now() >= deadline {
                    return Err(Error::Host("app-server endpoint cleanup unverified"));
                }
                self.clock.sleep(self.settings.limits.poll_interval)
            }
            self.stop_receipt = Some(StopReceipt {
                method: "close_owned_relay".into(),
                owned_process_absent: true,
                owned_target_replaced: false,
            });
        }
        self.quiescent = Some(seat.clone());
        // The host removed only its receipt-matched dead socket. Preserve attempt
        // journals/diagnostics; never kill-server, remove a shared cwd, or recurse.
        Ok(())
    }
    fn control(
        &mut self,
        seat: &SeatRecord,
        control: &NativeControl,
    ) -> Result<DeliveryEffect, Error> {
        let target = self.target(seat)?.clone();
        let kind = match control {
            NativeControl::InspectSession => ControlKind::InspectSession,
            NativeControl::InspectTools => ControlKind::InspectTools,
            NativeControl::BranchCurrent => ControlKind::BranchCurrent,
            NativeControl::BranchToTurn(_) => ControlKind::BranchToTurn,
            NativeControl::Exit => ControlKind::Exit,
        };
        let mut definitions = self
            .registration
            .controls
            .iter()
            .filter(|d| d.profile_id == seat.profile && d.kind == kind);
        let definition = definitions
            .next()
            .ok_or(Error::Invalid("native control not registered"))?;
        if definitions.next().is_some() {
            return Err(Error::Invalid("ambiguous native control"));
        }
        let input = PreparedInput::control(self.operation.clone(), control, definition)?;
        let policy = self.policy(&target, &seat.profile, definition.operation)?;
        // Distinct actions cannot alias; the same uncertain action cannot replay.
        let attempt = AttemptId::new(format!("control-{}-{kind:?}", self.operation.as_str()))?;
        let deadline = self.deadline()?;
        let mut host = self.reopen_scoped(&target, deadline, kind == ControlKind::Exit)?;
        let mut journal = FileJournal::new(
            ScopedDirectory::reopen(target.directory.clone()).map_err(host_error)?,
            self.settings.journal_bytes,
        )
        .map_err(host_error)?;
        // Controls use their explicit surface guard, not the business T3 gate.
        // Empty protocol facts stay Unknown and are never written as bindings.
        let protocol = collect_protocol(
            &target,
            &seat.identity.instance,
            &seat.server_key,
            &[],
            self.clock.now(),
            self.settings.freshness,
        );
        let report = inject_with_contract(
            &mut host,
            InjectionRequest {
                target: &target,
                input: &input,
                attempt: &attempt,
                operation: definition.operation,
                policy: &policy,
                protocol: &protocol,
                protocol_requirement: ProtocolRequirement::ServerAndClientBinding,
                server_key: &seat.server_key,
                deadline,
                freshness: self.settings.freshness,
                bootstrap: None,
                lane: None,
            },
            &mut journal,
            None,
            self.clock,
        );
        if report.persistence != PersistenceState::Durable || !report.problems.is_empty() {
            return Err(Error::NativeControl(Box::new(report)));
        }
        Ok(report.effect_floor)
    }
    fn session_evidence(&mut self, seat: &SeatRecord) -> Result<ScopedSessionEvidence, Error> {
        // A provider must explicitly register this control. Passive-only adapters
        // retain their existing capture path. Never query newest/global sessions.
        let inspect = self.registration.controls.iter().any(|control| {
            control.profile_id == seat.profile && control.kind == ControlKind::InspectSession
        });
        if inspect {
            let deadline = self.deadline()?;
            loop {
                let ready = self.readiness(seat)?;
                if matches!(ready.pane.outcome, crate::contract::probe::ProbeOutcome::Observed(ref pane) if pane.surface == InputSurface::ComposerReady)
                {
                    break;
                }
                self.startup_if_present(seat)?;
                if self.clock.now() >= deadline {
                    return Err(Error::SessionInspectNotReady);
                }
                self.clock.sleep(self.settings.limits.poll_interval);
            }
            if self.control(seat, &NativeControl::InspectSession)? != DeliveryEffect::Submitted {
                return Err(Error::Host("native session control unconfirmed"));
            }
        }
        let target = self.target(seat)?.clone();
        let deadline = self.deadline()?;
        let startup_error = |error| self.relay_refusal(seat, &target.directory, &target.binding, deadline).unwrap_or(error);
        let mut host = self.reopen(&target, deadline).map_err(startup_error)?;
        let lane = host.acquire_lane(&target).map_err(host_error)?;
        let scoped = |scope, record: Vec<u8>, origin| ScopedSessionEvidence {
            scope, provider: seat.provider.clone(), native: seat.native.clone(), cwd: seat.cwd.clone(),
            origin, evidence_kind: seat.evidence_kind, evidence_sha256: digest(&record), record,
        };
        if crate::providers::owned_relay_worker(seat.provider.as_str()) {
            // The verified child has been published; only now start its native thread.
            host.validate_target(&target, self.clock, deadline)
                .map_err(host_error).map_err(startup_error)?;
            if seat.session.is_none() {
                host.directory()
                    .create_file("relay-open", target.binding.as_bytes())
                    .map_err(|_| Error::Fence)?;
            }
            let structured = crate::providers::structured_leaf(seat.provider.as_str()).is_some();
            loop {
                let expired = self.clock.now() >= deadline;
                if expired && !structured {
                    return Err(Error::Host("app-server thread not confirmed"));
                }
                // The supervisor publishes a terminal error on the same bound
                // receipt as readiness. Fail immediately; the child may already
                // have exited, so don't require liveness to report a refusal.
                if let Some(receipt) = relay_receipt(host.directory(), seat, &target.binding, target.process.identity.pid)? {
                    if structured {
                        match receipt["model_verification"].as_str() {
                            Some("verified") if receipt["model"].is_string() => {}
                            Some("unverified") if receipt["model"].is_null() || receipt["model"].is_string() => {}
                            _ => return Err(Error::Fence),
                        }
                    } else if !receipt["model"].is_string() {
                        return Err(Error::Fence);
                    }
                    if expired {
                        break;
                    }
                    host.validate_target(&target, self.clock, deadline)
                        .map_err(host_error)?;
                    let source = if structured {
                        "relay-session"
                    } else {
                        "codex-thread"
                    };
                    let scope = target.scope(0, self.clock.now(), self.settings.freshness, source);
                    return Ok(scoped(
                        scope,
                        receipt["thread"]
                            .as_str()
                            .ok_or(Error::Fence)?
                            .as_bytes()
                            .to_vec(),
                        CaptureOrigin::CurrentNativeSession,
                    ));
                }
                if expired {
                    break;
                }
                self.clock.sleep(self.settings.limits.poll_interval)
            }
            return Err(Error::Host("structured session not confirmed"));
        }
        let capture = |host: &mut TmuxHost<RealCommandRunner>| {
            host.capture(&target, self.clock, deadline, self.settings.freshness)
        };
        let passive = !inspect && self.registration.descriptor.session.fresh == FreshSession::CaptureAfterLaunch;
        if passive {
            let hook = self.registration.hooks.session.require("H4 current session")?;
            loop {
                let frame = capture(&mut host).map_err(|error| {
                    if error.kind == crate::host::HostErrorKind::Deadline { Error::SessionInspectNotReady }
                    else { host_error(error) }
                })?;
                if frame.mode != PaneMode::Normal { return Err(Error::SessionInspectNotReady); }
                let evidence = scoped(frame.scope, frame.text.into_bytes(), CaptureOrigin::CurrentNativeSession);
                match hook.bind(&evidence) {
                    Ok(_) => {
                        if !crate::host::process::process_cwd_matches(target.process.identity.pid, &seat.cwd.path) {
                            return Err(Error::SessionInspectNotReady);
                        }
                        host.validate_target(&target, self.clock, deadline).map_err(host_error)?;
                        return Ok(evidence);
                    }
                    Err(PENDING_NATIVE_SESSION) => {}
                    Err(error) => return Err(error.into()),
                }
                if self.clock.now().saturating_add(self.settings.limits.poll_interval) >= deadline {
                    return Err(Error::SessionInspectNotReady);
                }
                self.clock.sleep(self.settings.limits.poll_interval);
            }
        }
        let frame = capture(&mut host).map_err(host_error)?;
        let (record, origin, scope) = if self.registration.descriptor.session.fresh == FreshSession::Preassigned {
            let id = self.explicit_session.as_ref().ok_or(Error::Invalid("native session allocation receipt missing"))?;
            // The allocated exact-ID argv is paired with a live image-fenced
            // ready launch, not labelled as a native transcript echo.
            let deadline = self.deadline()?;
            let mut last_surface = None;
            let scope = loop {
                let ready = self.readiness(seat)?;
                if let crate::contract::probe::ProbeOutcome::Observed(ref pane) = ready.pane.outcome {
                    last_surface = Some(pane.surface);
                }
                if matches!(ready.process.outcome, crate::contract::probe::ProbeOutcome::Observed(ref process) if process.process == target.process.identity)
                    && matches!(ready.pane.outcome, crate::contract::probe::ProbeOutcome::Observed(ref pane) if pane.surface == InputSurface::ComposerReady)
                {
                    break ready.pane.scope;
                }
                if self.clock.now() >= deadline {
                    let name = "startup-timeout.capture.txt";
                    let path = target.directory.path.join(name);
                    let mut surface = last_surface.map_or_else(|| "unknown".into(), |value| format!("{value:?}"));
                    // The readiness budget is exhausted. Allow one bounded diagnostic
                    // capture before compensation destroys the pane, not another probe.
                    let capture_deadline = self.clock.now().saturating_add(self.settings.action_budget.min(Duration::from_secs(2)));
                    let capture = host.capture(&target, self.clock, capture_deadline, self.settings.freshness)
                        .map_err(|error| error.to_string())
                        .and_then(|frame| {
                            if frame.text.trim().is_empty() { surface = "blank".into(); }
                            let directory = ScopedDirectory::reopen(target.directory.clone()).map_err(|error| error.to_string())?;
                            directory.create_file(name, frame.text.as_bytes())
                                .map(|_| ()).map_err(|failure| failure.error.to_string())
                        });
                    let unavailable = capture.err().map_or_else(String::new, |error| format!("; capture=unavailable({error})"));
                    return Err(Error::StartupTimeout(format!(
                        "explicit session startup not ready; last_surface={surface}; capture_path={}{unavailable}", path.display()
                    )));
                }
                self.clock.sleep(self.settings.limits.poll_interval);
            };
            (id.as_str().as_bytes().to_vec(), CaptureOrigin::ExplicitResumeLaunch, scope)
        } else {
            (frame.text.into_bytes(), CaptureOrigin::CurrentNativeSession, frame.scope)
        };
        let evidence = scoped(scope, record, origin);
        if let Some(panel) = self.registration.session_panel {
            let policy = self.policy(&target, &seat.profile, Operation::SessionInspect)?;
            if panel.profile_id != seat.profile || panel.policy_sha256 != policy.profile().policy_sha256 { return Err(Error::Fence); }
            self.registration.hooks.session.require("H4 current session")?.bind(&evidence)?;
            drop(lane);
            let mut journal = FileJournal::new(ScopedDirectory::reopen(target.directory.clone()).map_err(host_error)?, self.settings.journal_bytes).map_err(host_error)?;
            crate::runtime::native_panel::close_session_panel(&mut host, crate::runtime::native_panel::SessionPanelRequest {
                target: &target, interaction: *self.registration.hooks.interaction.require("H6 session panel")?,
                policy: panel, operation: &self.operation, clock: self.clock, deadline, freshness: self.settings.freshness,
            }, &mut journal).map_err(host_error)?;
        }
        Ok(evidence)
    }
    fn remove_owned(&mut self, resource: &OwnedResourceReceipt) -> Result<bool, Error> {
        let Some(seat) = &self.quiescent else {
            return Ok(false);
        };
        if !seat.resources.contains(resource) || resource.owner != seat.identity {
            return Err(Error::Fence);
        }
        let root = if seat.workspace_resources.contains(&resource.kind) {
            seat.cwd.clone()
        } else {
            let target = self.target(seat)?;
            let runtime = target.directory.path.parent().ok_or(Error::Fence)?;
            if resource.path.root() != runtime {
                return Err(Error::Fence);
            }
            crate::host::process::resolve_cwd_like(runtime, &seat.cwd).map_err(host_error)?
        };
        remove_quiescent(&root, &seat.identity, resource).map_err(host_error)
    }
}
/// Pure first-business preparation. This grants no transport authority; the
/// executor still owns current T1/T2/T3, durable bootstrap and one-key delivery.
pub fn prepare_business_envelope(
    descriptor: &ProviderDescriptor,
    job: &DeliveryJob,
    initial_prompt: Option<&str>,
) -> Result<PreparedEnvelope, Error> {
    let logical = if job.operation == Operation::FirstBusiness
        && descriptor.prompt.carrier == Support::Supported(PromptCarrier::RuntimeBridge)
    {
        let prompt = initial_prompt.ok_or(Error::Invalid("first-business prompt missing"))?;
        let hash = digest(prompt.as_bytes());
        if prompt.is_empty() || !job.target.resources.iter().any(|resource| {
            resource.kind == ResourceKind::Prompt && resource.owner == job.target.identity
                && resource.exclusive
                && matches!(resource.write_effect, ResourceWriteEffect::Written { bytes_sha256 } if bytes_sha256 == hash)
        }) { return Err(Error::Fence); }
        LogicalEnvelope { content: format!("{prompt}\n\n{}", job.envelope.content), ..job.envelope.clone() }
    } else { job.envelope.clone() };
    Ok(PreparedEnvelope::from_logical(&logical)?)
}
/// A deferred plugin can be triggered only while both original protocol
/// probes are current and inconclusive. No handshake is inferred here.
pub fn deferred_mcp_deadline(
    seat: &SeatRecord,
    protocol: &ProtocolSnapshot,
    now: Duration,
) -> Option<Duration> {
    use crate::contract::probe::{EvidenceExpectation, Probe, ProbeOutcome};

    fn pending_until<T>(probe: &Probe<T>, expected: &EvidenceExpectation<'_>) -> Option<Duration> {
        let scope = &probe.scope;
        if !scope.is_current(expected)
            || !matches!(
                probe.outcome,
                ProbeOutcome::Pending { .. } | ProbeOutcome::Unknown(_)
            )
        {
            return None;
        }
        Some(scope.observed_at.saturating_add(scope.valid_for))
    }

    if seat.bootstrap_used {
        return None;
    }
    let expected = EvidenceExpectation {
        identity: &seat.identity,
        endpoint: &seat.endpoint,
        pane: &seat.pane,
        binding: &seat.binding_key,
        session: seat.session.as_ref().map(|s| &s.native_session),
        minimum_sequence: 0,
        now,
        process: seat.process.as_ref()?,
        profile_id: &seat.profile,
        server_key: &seat.server_key,
    };
    let server = pending_until(&protocol.server, &expected)?;
    let binding = pending_until(&protocol.binding, &expected)?;
    Some(server.min(binding))
}

// ClientBinding rechecks the binding before paste, not the server. Bound the
// reservation by both observations without shortening post-submit observation.
struct FirstInput<'a> {
    commit: &'a mut dyn BootstrapCommit,
    expires: Duration,
}

impl BootstrapCommit for FirstInput<'_> {
    fn consume(
        &mut self,
        owner: &InstanceIdentity,
        attempt: &AttemptId,
        clock: &dyn Clock,
        deadline: Duration,
    ) -> Result<(), HostError> {
        self.commit
            .consume(owner, attempt, clock, deadline.min(self.expires))
    }
}

impl DeliveryHost for PhysicalRuntime<'_> {
    fn deliver(&mut self, job: &DeliveryJob) -> Result<DeliveryReceipt, Error> {
        if job.channel != Channel::Tmux {
            return Err(Error::Invalid("physical delivery channel"));
        }
        let target = self.target(&job.target)?.clone();
        // A borrow of bootstrap must not borrow the descriptor/evidence registry.
        let bootstrap = self.bootstrap.take();
        let policy = self.policy(&target, &job.target.profile, job.operation)?;
        if policy.profile().policy_sha256 != job.policy_sha256 {
            return Err(Error::Fence);
        }
        let protocol = self
            .protocol
            .as_ref()
            .ok_or(Error::Invalid("protocol evidence missing"))?;
        let mut reservation = if job.operation == Operation::FirstBusiness
            && policy.interaction().defers_mcp_until_first_input()
        {
            let expires = deferred_mcp_deadline(&job.target, protocol, self.clock.now());
            bootstrap
                .zip(expires)
                .map(|(commit, expires)| FirstInput { commit, expires })
        } else {
            None
        };
        let protocol_requirement = if reservation.is_some() {
            ProtocolRequirement::ClientBinding
        } else {
            ProtocolRequirement::HostSend
        };
        // One immutable final-token envelope enters the existing journal/paste
        // executor. No separate prompt submit, shell typing or replay loop.
        let envelope = prepare_business_envelope(
            self.registration.descriptor, job, self.initial_prompt.as_deref(),
        )?;
        let input = PreparedInput::business(&envelope);
        let deadline = self.deadline()?;
        let mut host = self.reopen(&target, deadline)?;
        let mut journal = FileJournal::new(
            ScopedDirectory::reopen(target.directory.clone()).map_err(host_error)?,
            self.settings.journal_bytes,
        )
        .map_err(host_error)?;
        let report = deliver_envelope(
            &mut host,
            InjectionRequest {
                target: &target,
                input: &input,
                attempt: &job.attempt,
                operation: job.operation,
                policy: &policy,
                protocol,
                protocol_requirement,
                server_key: &job.target.server_key,
                deadline,
                freshness: self.settings.freshness,
                bootstrap: reservation
                    .as_mut()
                    .map(|claim| claim as &mut dyn BootstrapCommit),
                lane: None,
            },
            &mut journal,
            None,
            self.clock,
        );
        report
            .business_receipt()
            .ok_or(Error::Invalid("business receipt missing"))
    }
}

#[cfg(test)]
mod tests {
    use super::{confirm_close, host_error, CloseReceipt, Error, ProcessState, StepOutcome};
    use crate::host::{
        tmux::{parse_pane, PaneMetadataStage},
        HostError, HostErrorKind,
    };

    #[test]
    fn close_requires_both_confirmed_action_and_exit_and_preserves_failure_facts() {
        for outcome in [
            StepOutcome::Confirmed,
            StepOutcome::NoEffect,
            StepOutcome::MayHaveOccurred,
        ] {
            for native in [
                ProcessState::Alive,
                ProcessState::Exited,
                ProcessState::Replaced,
                ProcessState::Unknown(HostError::new("process birth", HostErrorKind::Unknown)),
            ] {
                let receipt = CloseReceipt {
                    pane_close: crate::host::transport::ActionResult {
                        outcome,
                        error: (outcome != StepOutcome::Confirmed)
                            .then(|| HostError::new("owned pane close", HostErrorKind::Command)),
                    },
                    native: native.clone(),
                    socket_cleanup: crate::host::transport::ActionResult::confirmed(),
                    socket_preserved: false,
                    shared_endpoint: false,
                };
                let result = confirm_close(receipt.clone(), false);
                if outcome == StepOutcome::Confirmed && native == ProcessState::Exited {
                    assert_eq!(result, Ok(()));
                } else {
                    let error = result.unwrap_err();
                    assert_eq!(error, Error::NativeClose(Box::new(receipt)));
                    let shown = error.to_string();
                    assert!(shown.contains(&format!("pane_outcome={outcome:?}")));
                    assert!(shown.contains(&format!("native={native:?}")));
                    assert!(shown.contains("socket_preserved=false"));
                    if outcome != StepOutcome::Confirmed {
                        assert!(shown.contains("owned pane close"));
                        assert!(shown.contains("Command"));
                    }
                }
            }
        }
    }

    #[test]
    fn close_requires_confirmed_socket_absence_and_exposes_cleanup_errors() {
        use crate::host::transport::ActionResult;
        for socket_cleanup in [ActionResult::confirmed(),
            ActionResult::refused(HostError::new("socket replacement", HostErrorKind::Ownership)),
            ActionResult::uncertain(HostError::new("socket sync", HostErrorKind::Unknown))]
        {
            for socket_preserved in [false, true] {
                let receipt = CloseReceipt { pane_close: ActionResult::confirmed(), native: ProcessState::Exited,
                    socket_cleanup: socket_cleanup.clone(), socket_preserved, shared_endpoint: false };
                let result = confirm_close(receipt.clone(), false);
                if socket_cleanup.outcome == StepOutcome::Confirmed && !socket_preserved {
                    assert_eq!(result, Ok(()));
                } else {
                    let shown = result.unwrap_err().to_string();
                    assert!(shown.contains(&format!("socket_outcome={:?}", socket_cleanup.outcome)));
                    assert!(shown.contains(&format!("socket_preserved={socket_preserved}")));
                    if let Some(error) = &socket_cleanup.error { assert!(shown.contains(error.operation)); }
                }
            }
        }
    }

    #[test]
    fn shared_close_requires_matching_ownership_without_claiming_socket_absence() {
        use crate::host::transport::ActionResult;
        let receipt = CloseReceipt { pane_close: ActionResult::confirmed(), native: ProcessState::Exited,
            socket_cleanup: ActionResult::confirmed(), socket_preserved: true, shared_endpoint: true };
        assert_eq!(confirm_close(receipt.clone(), true), Ok(()));
        assert!(confirm_close(receipt.clone(), false).is_err());
        let mut private = receipt.clone(); private.shared_endpoint = false;
        assert!(confirm_close(private, true).is_err());
        let mut failed = receipt; failed.pane_close = ActionResult::refused(HostError::new("owned pane close", HostErrorKind::Ownership));
        assert!(confirm_close(failed, true).is_err());
    }

    #[test]
    fn pane_metadata_diagnostics_survive_the_lifecycle_error_boundary() {
        for (stage, label) in [
            (PaneMetadataStage::NewSession, "new-session"),
            (PaneMetadataStage::Query, "query"),
        ] {
            let error = parse_pane(b"$0\t@0\n", stage).unwrap_err();
            let shown = error.to_string();
            let mapped = host_error(error);
            assert!(matches!(&mapped, Error::HostDiagnostic(_)));
            // Lifecycle::finish persists this Display string in operation.failure.
            assert_eq!(mapped.to_string(), shown);
            assert!(shown.contains("field count (expected 13)"));
            assert!(shown.contains(&format!("stage={label}; fields=2;")));
            assert!(shown.contains(r"$0\t@0\n"));
        }
    }

    #[test]
    fn bound_process_diagnostics_survive_the_lifecycle_error_boundary() {
        let mut error = HostError::new(
            "native instance not alive or replaced",
            HostErrorKind::Unknown,
        );
        error.process = Some(Box::new(crate::host::tmux::BoundProcessDiagnostic {
            expected_pid: 44123,
            pane_dead: false,
            require_alive: false,
            sampled: Some(crate::host::process::ProcessState::Unknown(HostError::new(
                "process birth",
                HostErrorKind::Io(std::io::ErrorKind::PermissionDenied),
            ))),
        }));
        let shown = error.to_string();
        let mapped = host_error(error);
        assert!(matches!(&mapped, Error::HostDiagnostic(_)));
        assert_eq!(mapped.to_string(), shown);
        assert!(shown.contains("expected_pid=44123"));
        assert!(shown.contains("process birth"));
        assert!(shown.contains("PermissionDenied"));
    }

    #[test]
    fn other_host_errors_keep_the_existing_opaque_contract() {
        assert_eq!(
            host_error(HostError::new("tmux spawn", HostErrorKind::Command)),
            Error::Host("tmux spawn")
        );
    }
}
