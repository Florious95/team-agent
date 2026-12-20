//! A host send is never held back because the recipient is busy. The executor admits a composer
//! that reads `Busy` or `Queued` exactly like a ready one; every other surface still withholds input
//! with zero keys. Busy decides only whether a provider presses its busy second Enter: providers
//! that queue natively get one paste and exactly one Enter, idle or busy; `grok_build` and `cursor`
//! get one Enter when idle and at most one more when busy, never a third key.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod physical_support;
use physical_support::*;
use std::time::Duration;

use team_agent_contract::contract::delivery::*;
use team_agent_contract::contract::descriptor::*;
use team_agent_contract::contract::probe::ProcessAliveEvidence;
use team_agent_contract::contract::types::*;
use team_agent_contract::host::clock::Clock;
use team_agent_contract::host::transport::*;
use team_agent_contract::host::HostError;
use team_agent_contract::runtime::delivery::*;
use team_agent_contract::runtime::probes::ProtocolRequirement;

/// The fixture pane, except that until the first paste its screen reads `start` with no message
/// of ours on it: the recipient's own state before this send.
struct Before {
    inner: FakeTransport,
    start: &'static str,
}

impl PhysicalTransport for Before {
    fn acquire_lane(&mut self, target: &TargetReceipt) -> Result<Box<dyn InputLease>, HostError> {
        self.inner.acquire_lane(target)
    }
    fn validate_target(&mut self, target: &TargetReceipt, clock: &dyn Clock, deadline: Duration) -> Result<ProcessAliveEvidence, HostError> {
        self.inner.validate_target(target, clock, deadline)
    }
    fn capture(&mut self, target: &TargetReceipt, clock: &dyn Clock, deadline: Duration, freshness: Duration) -> Result<HostCapture, HostError> {
        let mut capture = self.inner.capture(target, clock, deadline, freshness)?;
        if self.inner.pasted.is_empty() {
            capture.text = format!("{}|-", self.start);
        }
        Ok(capture)
    }
    fn prepare_host_mode(&mut self, target: &TargetReceipt, clock: &dyn Clock, deadline: Duration) -> HostPreparation {
        self.inner.prepare_host_mode(target, clock, deadline)
    }
    fn stage_buffer(&mut self, target: &TargetReceipt, name: &str, bytes: &[u8], mode: PasteMode, clock: &dyn Clock, deadline: Duration) -> ActionResult {
        self.inner.stage_buffer(target, name, bytes, mode, clock, deadline)
    }
    fn paste_buffer(&mut self, target: &TargetReceipt, name: &str, mode: PasteMode, clock: &dyn Clock, deadline: Duration) -> ActionResult {
        self.inner.paste_buffer(target, name, mode, clock, deadline)
    }
    fn release_buffer(&mut self, target: &TargetReceipt, name: &str, clock: &dyn Clock, deadline: Duration) -> ActionResult {
        self.inner.release_buffer(target, name, clock, deadline)
    }
    fn key(&mut self, target: &TargetReceipt, key: PhysicalKey, clock: &dyn Clock, deadline: Duration) -> ActionResult {
        self.inner.key(target, key, clock, deadline)
    }
}

/// One ordinary send through the shared executor with the one-Enter fixture recipe.
fn send(start: &'static str, after_enter: &str) -> (InjectionReport, Before) {
    let target = target();
    let d = descriptor("single", &target.native);
    let h = hooks();
    let p = policy(&d, &h, &target, Operation::OrdinarySend);
    let e = envelope("message-one", "work item");
    let input = PreparedInput::business(&e);
    let attempt = AttemptId::new("attempt-one").unwrap();
    let clock = FakeClock::default();
    let proto = protocol(&target, clock.now());
    let mut transport = Before { inner: FakeTransport::new(target.clone(), after_enter, "message-one"), start };
    let mut journal = MemoryJournal::default();
    let report = deliver_envelope(
        &mut transport,
        InjectionRequest {
            target: &target,
            input: &input,
            attempt: &attempt,
            operation: Operation::OrdinarySend,
            policy: &p,
            protocol: &proto,
            protocol_requirement: ProtocolRequirement::ServerAndClientBinding,
            server_key: "fixture-server",
            deadline: Duration::from_secs(3),
            freshness: Duration::from_millis(100),
            bootstrap: None,
            lane: None,
        },
        &mut journal,
        None,
        &clock,
    );
    (report, transport)
}

fn assert_one_paste_one_enter(start: &'static str) {
    let (report, transport) = send(start, "single");
    assert_eq!(
        (transport.inner.pasted.len(), transport.inner.keys.clone(), report.disposition),
        (1, vec![PhysicalKey::Enter], InjectionDisposition::NativeAccepted),
        "a recipient whose screen reads {start} gets one paste and one Enter, never a wait or a refusal; report={report:?}"
    );
}

#[test]
fn r_busy_recipient_gets_one_paste_and_one_enter() {
    assert_one_paste_one_enter("BUSY");
}

#[test]
fn r_queued_recipient_gets_one_paste_and_one_enter() {
    assert_one_paste_one_enter("QUEUE");
}

#[test]
fn g_ready_recipient_gets_one_paste_and_one_enter() {
    assert_one_paste_one_enter("READY");
}

#[test]
fn g_non_composer_surfaces_still_withhold_input() {
    for start in ["WARNING", "PASTED", "SHELL"] {
        let (report, transport) = send(start, "single");
        assert!(
            transport.inner.pasted.is_empty() && transport.inner.keys.is_empty() && report.effect_floor == DeliveryEffect::NoEffect,
            "{start}: no paste and no key; report={report:?}"
        );
    }
}

#[test]
fn g_busy_after_the_enter_never_adds_a_key_to_a_one_enter_recipe() {
    let (report, transport) = send("READY", "busy");
    assert_eq!(transport.inner.keys, vec![PhysicalKey::Enter], "report={report:?}");
    assert_eq!(transport.inner.pasted.len(), 1);
}

fn business_budgets(descriptor: &ProviderDescriptor) -> Vec<(&'static str, u16, u16)> {
    descriptor
        .input
        .profiles
        .require("profiles")
        .unwrap()
        .iter()
        .filter(|profile| profile.operations.contains(&Operation::OrdinarySend))
        .map(|profile| {
            let policy = profile.policy.require("policy").unwrap();
            (profile.id, policy.max_submit_keys, policy.key_upper_bound().unwrap())
        })
        .collect()
}

#[test]
fn r_cursor_business_recipe_allows_exactly_one_busy_second_enter() {
    let budgets = business_budgets(&team_agent_contract::providers::cursor::CURSOR_DESCRIPTOR);
    assert!(!budgets.is_empty());
    for (profile, max, bound) in budgets {
        assert_eq!((max, bound), (2, 2), "cursor {profile}: busy-submit Category 2 has a key budget of two Enters");
    }
    let policy = team_agent_contract::providers::cursor::interaction::PROFILES[0].policy.require("policy").unwrap();
    assert_eq!((policy.retry_budget.clone(), policy.confirmation_steps.len()), (RetryBudget::Never, 0), "the second Enter is never a retry or a confirmation");
}

#[test]
fn g_grok_business_recipe_keeps_its_queue_flush_as_the_busy_second_enter() {
    let budgets = business_budgets(&team_agent_contract::providers::grok_build::GROK_BUILD_DESCRIPTOR);
    assert!(!budgets.is_empty());
    for (profile, max, bound) in budgets {
        assert_eq!((max, bound), (2, 2), "grok_build {profile}");
    }
}

#[test]
fn g_natively_queueing_providers_never_press_a_second_key() {
    use team_agent_contract::providers::{claude, codex, pi};
    for (name, descriptor) in [
        ("claude_tui", &claude::CLAUDE_DESCRIPTOR),
        ("codex_tui", &codex::CODEX_DESCRIPTOR),
        ("pi_tui", &pi::PI_DESCRIPTOR),
        ("kiro", &team_agent_contract::kiro::KIRO_DESCRIPTOR),
        ("agy_tui", &team_agent_contract::providers::agy::AGY_DESCRIPTOR),
    ] {
        let budgets = business_budgets(descriptor);
        assert!(!budgets.is_empty(), "{name}");
        for (profile, max, bound) in budgets {
            assert_eq!((max, bound), (1, 1), "{name} {profile}: busy-submit Category 1 is one paste and one Enter");
        }
    }
}
