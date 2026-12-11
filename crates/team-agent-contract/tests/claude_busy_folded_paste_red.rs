//! A Team message sent to a busy Claude Code seat is still pasted once and submitted with one
//! Enter. Busy-submit Category 1: the executor never waits for the recipient to go idle. While
//! Claude works, its composer is empty under a live spinner row; the multi-line paste folds to
//! `[Pasted text #N +M lines]`, and Enter hands the message to Claude's own queue (the full turn,
//! token included, drawn above a composer showing `Press up to edit queued messages`). That native
//! custody is the acceptance. The `/exit` control is still typed only into an idle composer.
//!
//! Frames follow tmux 120x40 captures of Claude Code 2.1.322 (named top rule, `❯` + U+00A0
//! composer row, `✽ Thinking… (…)` spinner with a tip row), with the workspace path replaced.
//!
//! `r_*` cases are RED before the fix; `g_*` cases are guards that stay green.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod physical_support;
use physical_support::*;
use std::time::Duration;

use team_agent_contract::contract::delivery::*;
use team_agent_contract::contract::hooks::InteractionHook;
use team_agent_contract::contract::probe::ProcessAliveEvidence;
use team_agent_contract::contract::types::*;
use team_agent_contract::host::clock::Clock;
use team_agent_contract::host::transport::*;
use team_agent_contract::host::HostError;
use team_agent_contract::providers::claude::interaction::{POLICY, PROFILE};
use team_agent_contract::providers::claude::{ClaudeAdapter, McpStdio, CLAUDE_DESCRIPTOR};
use team_agent_contract::runtime::delivery::*;
use team_agent_contract::runtime::probes::ProtocolRequirement;

const TOP_RULE: &str = "─────────────────────────────────────────────────────────────────────────────────────────────────────────────────── c2 ─";
const RULE: &str = "────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────";
const SPINNER: &str = "✽ Thinking… (11s · ↓ 518 tokens)\n  ⎿  Tip: Run /install-slack-app to use Claude in Slack";
const WORKING: &str = "❯ Team Agent message from leader:\n\n  Multi-minute task: list the line count of every file in the project.\n\n  [team-agent-token:earlier-message]\n\n  Searched for 1 pattern, listed 2 directories";
const QUEUED: &str = "Press up to edit queued messages";

/// A Claude Code 2.1.322 screen: banner, history, the rows just above the composer, the composer
/// between its named top rule and the bottom rule, then the status line and mode footer.
fn claude(history: &str, above: &str, composer: &str) -> String {
    format!(
        " ▐▛███▛█   Claude Code v2.1.322\n▝▜██████▀  Haiku 5.5 · Claude API\n ▝▝   ▝▝   /owned/cwd\n\n\n{history}\n\n{above}\n\n{TOP_RULE}\n❯\u{a0}{composer}\n{RULE}\n  Ctx: 38539 (4%) | Haiku 5.5 | work\n  ⏵⏵ bypass permissions on (shift+tab to cycle)\n"
    )
}

/// The full turn as Claude draws it above the composer: `❯` then indented rows.
fn turn(text: &str) -> String {
    text.lines()
        .enumerate()
        .map(|(i, line)| if i == 0 { format!("❯ {line}") } else if line.is_empty() { String::new() } else { format!("  {line}") })
        .collect::<Vec<_>>()
        .join("\n")
}

fn adapter() -> ClaudeAdapter {
    ClaudeAdapter::new(McpStdio { executable: "/owned/candidate".into(), arguments: vec!["contract-mcp".into()], environment: Default::default() })
        .unwrap()
}

fn claude_target() -> TargetReceipt {
    let mut target = target();
    target.provider = ProviderId::new("claude_tui").unwrap();
    target.native.harness = "claude".into();
    target.native.ui = "tui".into();
    target.native.platform = Platform::MacOs;
    target
}

/// Claude's pane: before the paste it shows `before`; after the paste, the folded placeholder under
/// the same rows above the composer; after Enter, the pasted turn above the composer: working on
/// it when the seat was idle, or held in Claude's queue when it was busy.
struct ClaudePane {
    inner: FakeTransport,
    above: &'static str,
    before: &'static str,
}

impl PhysicalTransport for ClaudePane {
    fn acquire_lane(&mut self, target: &TargetReceipt) -> Result<Box<dyn InputLease>, HostError> {
        self.inner.acquire_lane(target)
    }
    fn validate_target(&mut self, target: &TargetReceipt, clock: &dyn Clock, deadline: Duration) -> Result<ProcessAliveEvidence, HostError> {
        self.inner.validate_target(target, clock, deadline)
    }
    fn capture(&mut self, target: &TargetReceipt, clock: &dyn Clock, deadline: Duration, freshness: Duration) -> Result<HostCapture, HostError> {
        let mut capture = self.inner.capture(target, clock, deadline, freshness)?;
        let Some(pasted) = self.inner.pasted.first().map(|bytes| String::from_utf8(bytes.clone()).unwrap()) else {
            capture.text = claude(WORKING, self.above, self.before);
            return Ok(capture);
        };
        capture.text = if self.inner.keys.is_empty() {
            claude(WORKING, self.above, &format!("[Pasted text #2 +{} lines]", pasted.lines().count() - 1))
        } else if self.above.is_empty() {
            claude(&format!("{WORKING}\n\n{}", turn(&pasted)), SPINNER, "")
        } else {
            claude(&format!("{WORKING}\n\n{}\n  ctrl+x ctrl+s to send now", turn(&pasted)), SPINNER, QUEUED)
        };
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

/// One ordinary Team send to a Claude seat whose screen shows `above` over a composer holding
/// `before`, through the shared executor with Claude's own descriptor, profile and reader.
fn send(above: &'static str, before: &'static str) -> (InjectionReport, ClaudePane) {
    let target = claude_target();
    let adapter = adapter();
    let hooks = adapter.hooks();
    let operation = Operation::OrdinarySend;
    let evidence = CapabilityEvidence {
        provider: target.provider.clone(),
        native: target.native.clone(),
        profile_id: PROFILE.into(),
        policy_sha256: POLICY,
        candidate_sha256: target.candidate_sha256,
        evidence_sha256: POLICY,
        kind: target.evidence_kind,
        operation,
        channel: Channel::Tmux,
    };
    let policy = resolve_submit_policy(
        &CLAUDE_DESCRIPTOR,
        &hooks,
        &PolicyRequest {
            provider: target.provider.as_str(),
            native: &target.native,
            profile_id: PROFILE,
            operation,
            channel: Channel::Tmux,
            evidence: &evidence,
            required_evidence_kind: target.evidence_kind,
            candidate_sha256: target.candidate_sha256,
        },
    )
    .expect("Claude's profile resolves for the fixture seat");
    let envelope = envelope("message-one", "Reply SEEN-2 to the leader after your current step");
    let input = PreparedInput::business(&envelope);
    let attempt = AttemptId::new("attempt-one").unwrap();
    let clock = FakeClock::default();
    let proto = protocol(&target, clock.now());
    let mut pane = ClaudePane { inner: FakeTransport::new(target.clone(), "single", "message-one"), above, before };
    let mut journal = MemoryJournal::default();
    let report = deliver_envelope(
        &mut pane,
        InjectionRequest {
            target: &target,
            input: &input,
            attempt: &attempt,
            operation,
            policy: &policy,
            protocol: &proto,
            protocol_requirement: ProtocolRequirement::ServerAndClientBinding,
            server_key: "fixture-server",
            deadline: Duration::from_secs(5),
            freshness: Duration::from_millis(100),
            bootstrap: None,
            lane: None,
        },
        &mut journal,
        None,
        &clock,
    );
    (report, pane)
}

fn assert_one_paste_one_enter_accepted(above: &'static str, before: &'static str, state: &str) {
    let (report, pane) = send(above, before);
    assert_eq!(
        (pane.inner.pasted.len(), pane.inner.keys.clone(), report.disposition),
        (1, vec![PhysicalKey::Enter], InjectionDisposition::NativeAccepted),
        "a Claude seat {state} gets one paste and exactly one Enter, and Claude's queued turn is the \
         acceptance; the executor never waits for idle; report={report:?}"
    );
}

#[test]
fn r_a_busy_claude_seat_gets_one_paste_and_one_enter() {
    assert_one_paste_one_enter_accepted(SPINNER, "", "working under a live spinner with an empty composer");
}

#[test]
fn r_a_claude_seat_holding_queued_input_gets_one_paste_and_one_enter() {
    assert_one_paste_one_enter_accepted(SPINNER, QUEUED, "already holding queued input");
}

#[test]
fn g_an_idle_claude_seat_gets_one_paste_and_one_enter() {
    assert_one_paste_one_enter_accepted("", "", "that is idle");
}

#[test]
fn g_a_busy_claude_seat_with_a_typed_draft_is_never_pasted_into() {
    let (report, pane) = send(SPINNER, "half-typed user draft");
    assert_eq!(
        (pane.inner.pasted.len(), pane.inner.keys.clone()),
        (0, vec![]),
        "a composer holding someone else's draft takes no paste and no key; report={report:?}"
    );
}

/// Reader level: the folded placeholder of this attempt's paste is owned after a busy baseline.
fn frame(baseline: String, text: String, operation: Operation) -> CaptureFrame {
    let target = claude_target();
    let payload = "Team Agent message from fixture-sender:\n\nwork item\n\n[team-agent-token:message-one]";
    CaptureFrame {
        scope: target.scope(2, Duration::from_millis(200), Duration::from_secs(2), "fixture"),
        text,
        cwd: Some("/owned/cwd".into()),
        input: Some(InputShape {
            sha256: team_agent_contract::host::digest(payload.as_bytes()),
            bytes: payload.len(),
            lines: payload.lines().count(),
            first_line: payload.lines().next().unwrap().into(),
        }),
        baseline: Some(CaptureBaseline { scope: target.scope(1, Duration::from_millis(100), Duration::from_secs(2), "fixture"), text: baseline }),
        profile_id: PROFILE.into(),
        operation,
        message: matches!(operation, Operation::OrdinarySend).then(|| MessageId::new("message-one").unwrap()),
        attempt: Some(AttemptId::new("attempt-one").unwrap()),
        after_step: Some(StepKind::Paste),
        paste_latch: PasteLatch::NeverSeen,
    }
}

#[test]
fn r_the_folded_paste_after_a_busy_baseline_is_this_attempts_paste() {
    let observed = adapter().interpret(&frame(
        claude(WORKING, SPINNER, ""),
        claude(WORKING, SPINNER, "[Pasted text #2 +4 lines]"),
        Operation::OrdinarySend,
    ));
    assert!(
        matches!(observed.paste_latch, PasteLatch::Seen { .. })
            && observed.current_message.as_ref().map(MessageId::as_str) == Some("message-one")
            && observed.current_attempt.as_ref().map(AttemptId::as_str) == Some("attempt-one"),
        "an empty composer under a live spinner is an empty baseline: the new placeholder fitting this \
         payload is this attempt's paste; observed={:?} {:?} {:?}",
        observed.paste_latch,
        observed.current_message,
        observed.current_attempt
    );
}

#[test]
fn g_exit_is_typed_only_into_an_idle_composer() {
    for (baseline, owned) in [(claude(WORKING, "", ""), true), (claude(WORKING, SPINNER, ""), false), (claude(WORKING, SPINNER, QUEUED), false)] {
        let observed = adapter().interpret(&frame(baseline, claude(WORKING, "", "/exit"), Operation::Stop));
        assert_eq!(
            matches!(observed.paste_latch, PasteLatch::Seen { .. }),
            owned,
            "the /exit control is owned only after an idle baseline; observed={:?}",
            observed.paste_latch
        );
    }
}
