use super::{backend::{self, Backend, BackendError, Binding}, pump, registry};
use std::time::{Duration, Instant};
use team_agent_contract::{
    contract::{delivery::*, descriptor::{PromptCarrier, ResourceKind}, probe::ProbeOutcome, types::*},
    host::{clock::{Clock, RealClock}, digest, digest_hex},
    orchestration::{physical::{deferred_mcp_deadline, prepare_business_envelope, PhysicalRuntime, Registration},
        store::SeatRecord, supervisor::{DeliveryHost, DeliveryJob}},
    providers::owned_relay_worker,
};

// The stored-only receipt and MCP no-retry policy share this prefix.
pub(crate) fn non_composer(surface: InputSurface) -> String {
    if surface == InputSurface::ComposerContainsPaste {
        return "non_composer: active composer already contains unsubmitted content (ComposerContainsPaste); input withheld; review the draft manually before a new send".into();
    }
    format!(
        "non_composer: {surface:?}; input withheld; resolve the surface manually before a new send"
    )
}

/// The returned text is the exact physical payload, not the inbox copy.
#[expect(clippy::too_many_arguments, reason = "pass the native delivery contract and its runtime binding explicitly")]
pub(crate) fn send(binding: &Binding, seat: &SeatRecord, id: &str, sender: &str, content: &str, task: Option<&str>,
    deadline: Instant, tmux: std::path::PathBuf) -> Result<(bool, String), String> {
    let started = Instant::now();
    let err = |e: BackendError| e.to_string();
    let mut backend = Backend::open_for_send(&binding.workspace.path, &binding.team, tmux).map_err(err)?;
    let binding = &backend.binding;
    let seat = backend.store.assert_current(&seat.identity).map_err(|e| format!("identity_mismatch: {e}"))?;
    backend::validate_delivery_target(binding, &seat, deadline.saturating_duration_since(Instant::now()))
        .map_err(|e| format!("identity_mismatch: {e}"))?;
    if owned_relay_worker(seat.provider.as_str()) {
        return Err("structured inbox reference required".into());
    }
    let selected = registry::provider(seat.provider.as_str()).map_err(|e| e.to_string())?;
    let descriptor = selected.descriptor();
    let bridge = !seat.bootstrap_used && descriptor.prompt.carrier == Support::Supported(PromptCarrier::RuntimeBridge);
    let prompt = if bridge {
        Some(seat.resources.iter().find(|r| r.kind == ResourceKind::Prompt && r.owner == seat.identity && r.exclusive)
            .and_then(|r| std::fs::read_to_string(r.path.path()).ok()).ok_or("first_business_prompt_unverified")?)
    } else { None };
    let clock = RealClock::new();
    let adapter = backend::adapter(binding, &seat.identity, &seat.provider).map_err(err)?;
    let hooks = adapter.hooks();
    let hash = digest_hex(digest(id.as_bytes()));
    let attempt = AttemptId::new(&hash).map_err(|e| e.to_string())?;
    let settings = backend::settings(binding, selected);
    let candidate = backend::executing_candidate_sha().map_err(err)?;
    // Unlike a RuntimeBridge prompt, the first packet for a deferred MCP
    // plugin is the ordinary user message. Never substitute an empty turn.
    let deferred = if !seat.bootstrap_used
        && hooks
            .interaction
            .require("H6 InteractionHook")
            .is_ok_and(|h| h.defers_mcp_until_first_input())
        && backend
            .store
            .connections(&seat.identity)
            .map_err(|e| e.to_string())?
            .is_empty()
    {
        let protocol = pump::host_send_protocol(&mut backend, &seat, &clock).map_err(err)?;
        deferred_mcp_deadline(&seat, &protocol, clock.now()).map(|_| protocol)
    } else {
        None
    };
    let deferred_first = deferred.is_some();
    let operation = if bridge || deferred_first {
        Operation::FirstBusiness
    } else {
        Operation::OrdinarySend
    };
    let profile = descriptor.input.resolve(&seat.native, &seat.profile, operation, Channel::Tmux).map_err(|e| e.to_string())?;
    let budget = profile.policy.require("native submit policy").map_err(|e| e.to_string())?.timing.deadline;
    let deadline = deadline.min(started + budget);
    let message = MessageId::new(id).or_else(|_| MessageId::new(&hash)).map_err(|e| e.to_string())?;
    let sender = SeatId::new(sender).or_else(|_| SeatId::new(format!("sender_{}", sender.as_bytes().iter()
        .map(|b| format!("{b:02x}")).collect::<String>()))).map_err(|e| e.to_string())?;
    let job = DeliveryJob { target: seat, attempt, operation, channel: Channel::Tmux, policy_sha256: profile.policy_sha256,
        envelope: LogicalEnvelope { message, sender, task: task.map(str::to_owned), content: content.into() } };
    let rendered = prepare_business_envelope(descriptor, &job, prompt.as_deref())
        .map_err(|e| if bridge { "first_business_prompt_unverified".into() } else { e.to_string() })?;
    let mut host = PhysicalRuntime::new(Registration { descriptor, hooks: &hooks, controls: selected.controls(),
        startup: selected.startup(), session_panel: selected.session_panel() }, settings,
        OperationId::new(&hash).map_err(|e| e.to_string())?, &clock).map_err(|e| e.to_string())?;
    host.executing_candidate = Some(candidate);
    host.evidence = backend::policy_evidence(&job.target.provider, &job.target.native, candidate).map_err(|e| e.to_string())?;
    host.initial_prompt = prompt;
    let not_ready = "target_not_ready: team tools not loaded; message is safe in inbox";
    if let Some(protocol) = deferred {
        host.protocol = Some(protocol);
        host.bootstrap = Some(&mut backend.store);
    } else {
        loop {
            let protocol =
                pump::host_send_protocol(&mut backend, &job.target, &clock).map_err(err)?;
            if matches!(&protocol.server.outcome, ProbeOutcome::Observed(s) if s.initialize_response_written && s.tools_list_response_written)
            {
                host.protocol = Some(protocol);
                break;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(not_ready.into());
            }
            std::thread::sleep(left.min(Duration::from_millis(100)));
        }
    }
    host.cap_budget(deadline.saturating_duration_since(Instant::now())).map_err(|e| e.to_string())?;
    let receipt = host.deliver(&job).map_err(|e| if e.is_fence() {
        format!("identity_mismatch: {e}")
    } else { format!("physical input withheld: {e}") })?;
    let accepted = receipt.events.iter().any(|event| matches!(event, DeliveryEvent::NativeAcceptance { .. }));
    let submitted = receipt.events.iter().any(|event| matches!(event, DeliveryEvent::PhysicalStep(s)
        if s.kind == StepKind::InitialSubmit && s.outcome == StepOutcome::Confirmed));
    let uncertain = receipt.events.iter().any(|event| matches!(event, DeliveryEvent::PhysicalStep(s)
        if s.outcome == StepOutcome::MayHaveOccurred));
    if receipt.effect_floor != DeliveryEffect::NoEffect {
        if !deferred_first && !job.target.bootstrap_used {
            backend
                .store
                .mark_first_business_used(&job.target.identity)
                .map_err(|e| format!("uncertain: first-business receipt: {e}; do not replay"))?;
        }
        if accepted || (submitted && !uncertain) {
            return Ok((accepted, rendered.rendered().into()));
        }
        return Err("uncertain: physical input was not confirmed; do not replay".into());
    }
    match receipt.failure {
        Some(ContractError::Invalid("protocol-not-ready")) => Err(not_ready.into()),
        Some(ContractError::Invalid("input-not-ready" | "existing-composer-input" | "stale-or-noninput-capture")) => {
            let surface = host.surface(&job.target).ok().and_then(|(probe, _)| match probe.outcome {
                ProbeOutcome::Observed(p) => Some(p.surface), _ => None }).unwrap_or(InputSurface::ShellOrUnknown);
            Err(non_composer(surface))
        }
        Some(ContractError::Invalid("native-process-mismatch" | "native-target-unverified")) => Err("identity_mismatch: native target changed".into()),
        failure => Err(format!("physical input withheld: {failure:?}")),
    }
}
