//! Busy-submit Category 2 (one initial Enter, at most one more). The second Enter is pressed only
//! when the recipient already read Busy or Queued before the initial Enter, or when its own queued
//! marker for this message appears after it. A Busy that first appears after an idle Enter is the
//! recipient taking the message and starting work: it never triggers a second key. Another
//! message's queued marker never does either, and there is never a third key. A provider whose
//! busy queue always shows its own marker (Grok) takes the second Enter from that marker alone.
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

/// The fixture pane with a scripted screen: `before` until the paste, the fixture's own pasted
/// composer until the first key, then `after[n]` after key n + 1 (the last entry repeats).
struct Script {
    inner: FakeTransport,
    before: &'static str,
    after: &'static [&'static str],
}

impl PhysicalTransport for Script {
    fn acquire_lane(&mut self, target: &TargetReceipt) -> Result<Box<dyn InputLease>, HostError> {
        self.inner.acquire_lane(target)
    }
    fn validate_target(&mut self, target: &TargetReceipt, clock: &dyn Clock, deadline: Duration) -> Result<ProcessAliveEvidence, HostError> {
        self.inner.validate_target(target, clock, deadline)
    }
    fn capture(&mut self, target: &TargetReceipt, clock: &dyn Clock, deadline: Duration, freshness: Duration) -> Result<HostCapture, HostError> {
        let mut capture = self.inner.capture(target, clock, deadline, freshness)?;
        let keys = self.inner.keys.len();
        if self.inner.pasted.is_empty() {
            capture.text = self.before.to_owned();
        } else if keys > 0 {
            capture.text = self.after[(keys - 1).min(self.after.len() - 1)].to_owned();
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

/// One ordinary send to a Category 2 fixture seat; returns the report and the keys pressed.
fn send(before: &'static str, after: &'static [&'static str]) -> (InjectionReport, Vec<PhysicalKey>) {
    send_to("category-two", before, after)
}

fn send_to(mode: &str, before: &'static str, after: &'static [&'static str]) -> (InjectionReport, Vec<PhysicalKey>) {
    let target = target();
    let d = descriptor(mode, &target.native);
    assert!(matches!(d.input.busy_submit, BusySubmit::EnterAgain { .. }), "fixture: a Category 2 seat");
    let h = hooks();
    let p = policy(&d, &h, &target, Operation::OrdinarySend);
    let e = envelope("message-one", "work item");
    let input = PreparedInput::business(&e);
    let attempt = AttemptId::new("attempt-one").unwrap();
    let clock = FakeClock::default();
    let proto = protocol(&target, clock.now());
    let mut transport = Script { inner: FakeTransport::new(target.clone(), "single", "message-one"), before, after };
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
    let keys = transport.inner.keys.clone();
    (report, keys)
}

#[test]
fn r_idle_seat_that_turns_busy_after_its_enter_gets_exactly_one_enter() {
    let (report, keys) = send("READY|-", &["BUSY|-"]);
    assert_eq!(
        keys,
        vec![PhysicalKey::Enter],
        "Category 2, idle before the Enter: the Busy that follows is the seat starting work, never a second key; report={report:?}"
    );
}

#[test]
fn g_seat_busy_before_the_enter_gets_exactly_two_enters() {
    let (report, keys) = send("BUSY|-", &["BUSY|-", "ACCEPTED|message-one"]);
    assert_eq!(keys, vec![PhysicalKey::Enter, PhysicalKey::Enter], "busy before the Enter: one more Enter takes the message in now; report={report:?}");
}

#[test]
fn g_seat_queued_before_the_enter_gets_exactly_two_enters() {
    let (report, keys) = send("QUEUE|-", &["BUSY|-", "ACCEPTED|message-one"]);
    assert_eq!(keys, vec![PhysicalKey::Enter, PhysicalKey::Enter], "queued before the Enter counts as busy; report={report:?}");
}

#[test]
fn g_own_queued_marker_after_an_idle_enter_gets_exactly_two_enters() {
    let (report, keys) = send("READY|-", &["QUEUE|message-one", "ACCEPTED|message-one"]);
    assert_eq!(keys, vec![PhysicalKey::Enter, PhysicalKey::Enter], "the seat's own queued marker for this message: one more Enter; report={report:?}");
}

#[test]
fn g_another_messages_queued_marker_never_adds_a_key() {
    let (report, keys) = send("READY|-", &["QUEUE|other-message"]);
    assert_eq!(keys, vec![PhysicalKey::Enter], "a queued marker for another message is not ours; report={report:?}");
}

#[test]
fn g_never_a_third_key() {
    let (report, keys) = send("BUSY|-", &["BUSY|-"]);
    assert_eq!(keys, vec![PhysicalKey::Enter, PhysicalKey::Enter], "the Category 2 budget is two Enters; report={report:?}");
}

#[test]
fn r_marker_only_seat_idle_then_busy_after_its_enter_gets_exactly_one_enter() {
    let (report, keys) = send_to("queue", "READY|-", &["BUSY|-"]);
    assert_eq!(keys, vec![PhysicalKey::Enter], "report={report:?}");
}

#[test]
fn g_marker_only_seat_takes_its_second_enter_from_its_own_marker() {
    let (report, keys) = send_to("queue", "BUSY|-", &["QUEUE|message-one", "ACCEPTED|message-one"]);
    assert_eq!(keys, vec![PhysicalKey::Enter, PhysicalKey::Enter], "its own queued marker for this message; report={report:?}");
}

#[test]
fn g_marker_only_seat_busy_before_without_its_marker_gets_one_enter() {
    let (report, keys) = send_to("queue", "BUSY|-", &["BUSY|-"]);
    assert_eq!(keys, vec![PhysicalKey::Enter], "no marker of its own, no second Enter; report={report:?}");
}
