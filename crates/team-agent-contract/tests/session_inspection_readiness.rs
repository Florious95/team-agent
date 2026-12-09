//! Startup session capture of a seat whose session inspection types its own control into the
//! seat (such as Pi's session panel). The host's inspection waits for a ready composer within the
//! launch's startup bound before it types the control. An inspection the host still reports
//! inconclusive commits the seat with its observation deferred, and never kills the spawned
//! process.
//!
//! The host double scripts the inspection outcomes in order; every other host effect is the shared
//! controlled fake. `g_*` cases are guards that stay green.
mod support;
use std::collections::VecDeque;
use support::*;
use team_agent_contract::contract::{delivery::*, descriptor::*, fork::*, hooks::*, plan::*, types::*};
use team_agent_contract::orchestration::{lifecycle::*, store::*, Error};
use team_agent_contract::runtime::delivery::*;
use team_agent_contract::runtime::journal::*;

/// One scripted inspection answer: an error, or the fake's real evidence.
enum Answer {
    Fail(Error),
    Evidence,
}

struct ScriptedInspection {
    inner: FakeHost,
    script: VecDeque<Answer>,
    inspections: usize,
}

impl ScriptedInspection {
    fn new(script: Vec<Answer>) -> Self {
        Self { inner: FakeHost::default(), script: script.into(), inspections: 0 }
    }
}

impl LifecycleHost for ScriptedInspection {
    fn spawn(
        &mut self,
        descriptor: &ProviderDescriptor,
        resolved: &ResolvedLaunch,
        seat: &SeatRecord,
        plan: &LaunchPlan,
    ) -> Result<SpawnedProcess, Error> {
        self.inner.spawn(descriptor, resolved, seat, plan)
    }
    fn stop(&mut self, seat: &SeatRecord) -> Result<(), Error> {
        self.inner.stop(seat)
    }
    fn control(&mut self, seat: &SeatRecord, control: &NativeControl) -> Result<DeliveryEffect, Error> {
        self.inner.control(seat, control)
    }
    fn session_evidence(&mut self, seat: &SeatRecord) -> Result<ScopedSessionEvidence, Error> {
        self.inspections += 1;
        match self.script.pop_front().unwrap_or(Answer::Evidence) {
            Answer::Fail(error) => Err(error),
            Answer::Evidence => self.inner.session_evidence(seat),
        }
    }
    fn remove_owned(&mut self, resource: &OwnedResourceReceipt) -> Result<bool, Error> {
        self.inner.remove_owned(resource)
    }
}

fn inspection_report(identity: &InstanceIdentity, disposition: InjectionDisposition, effect: DeliveryEffect,
    code: &'static str) -> Error {
    Error::NativeControl(Box::new(InjectionReport {
        metadata: AttemptMetadata {
            owner: identity.clone(),
            attempt: AttemptId::new("inspect").unwrap(),
            correlation: Correlation::NativeControl(OperationId::new("inspect").unwrap()),
            operation: Operation::SessionInspect,
            policy_sha256: HASH,
            payload_sha256: HASH,
            payload_bytes: 8,
        },
        disposition,
        counts: PhysicalCounts::default(),
        effect_floor: effect,
        events: vec![],
        problems: vec![ExecutionProblem { code, host: None }],
        persistence: PersistenceState::Durable,
        bootstrap_consumed: false,
        unreleased_buffer: None,
        control_paste: None,
    }))
}

/// The composer was not ready, so the control was not typed: no effect, nothing pasted.
fn composer_not_ready(identity: &InstanceIdentity) -> Error {
    inspection_report(identity, InjectionDisposition::Deferred, DeliveryEffect::NoEffect, "input-not-ready")
}

/// The startup bound expired without a conclusive inspection.
fn bound_expired(identity: &InstanceIdentity) -> Error {
    inspection_report(identity, InjectionDisposition::Unresolved, DeliveryEffect::Submitted, "observation-deadline")
}

fn startup(store: &mut ContractStore, host: &mut ScriptedInspection, seat: &str) -> OperationRecord {
    let request = request(store.root(), seat);
    let descriptor = descriptor();
    let hooks = hooks();
    let id = OperationId::new(format!("start-{seat}")).unwrap();
    let mut io = FakeIo::new("unused");
    io.operation = id.clone();
    Lifecycle { store, host, io: &mut io }
        .startup(&Adapter { descriptor: &descriptor, hooks: &hooks, catalog: None }, &request, routing(seat), id)
        .unwrap()
}

#[test]
fn g_an_inspection_still_inconclusive_at_the_bound_is_deferred_and_keeps_the_spawn() {
    let sandbox = Sandbox::new();
    let mut store = sandbox.store();
    let identity = request(store.root(), "worker").identity;
    let mut host = ScriptedInspection::new(vec![
        Answer::Fail(composer_not_ready(&identity)),
        Answer::Fail(composer_not_ready(&identity)),
        Answer::Fail(bound_expired(&identity)),
    ]);
    let op = startup(&mut store, &mut host, "worker");
    let diagnostic = format!("outcome={:?} failure={:?} stopped={}", op.outcome, op.failure, host.inner.stopped);
    assert_eq!(op.outcome, Outcome::Committed, "seat lifecycle contract: {diagnostic}");
    assert!(op.target.session.is_none(), "seat lifecycle contract: no session is invented; {diagnostic}");
    assert!(
        op.failure.as_deref().is_some_and(|failure| failure.contains("session observation deferred")),
        "seat lifecycle contract: an inspection still inconclusive at the startup bound commits the seat with \
         `session observation deferred`; {diagnostic}"
    );
    assert_eq!(
        (host.inner.spawned, host.inner.stopped),
        (1, 0),
        "seat lifecycle contract: a deferred observation never kills the spawned process; {diagnostic}"
    );
}

#[test]
fn g_the_session_inspection_never_types_a_control_through_the_lifecycle_while_waiting() {
    let sandbox = Sandbox::new();
    let mut store = sandbox.store();
    let identity = request(store.root(), "worker").identity;
    let mut host = ScriptedInspection::new(vec![Answer::Fail(composer_not_ready(&identity)), Answer::Evidence]);
    let _ = startup(&mut store, &mut host, "worker");
    assert_eq!(
        host.inner.controls, 0,
        "seat lifecycle contract: waiting for a ready composer types no native control of its own"
    );
}
