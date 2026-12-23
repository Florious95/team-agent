//! M45: a brief taller than the input box scrolls the box. The executor must still know its own
//! paste there and press Enter once, and must never press Enter for anything else in a scrolled box.
//!
//! agy (Antigravity CLI 1.5.22) keeps its `>` prompt and shows `> ↑ N more lines` in place of the
//! hidden rows; Claude Code 2.1.354 writes the count into the top border (`─── ↑ N more ───`) and the
//! `❯` prompt row is hidden. In both, the visible rows are the end of the input, so this message's
//! exact token on the last visible row is what identifies the paste. A named Claude session also
//! draws its name at the right of that border, scrolled or not.
//!
//! Every case runs the shared executor or the provider's own screen reader on drawn screens.
//! `r_*` cases are RED before the fix; `g_*` cases are guards that stay green.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod physical_support;
use physical_support::*;
use std::time::Duration;

use team_agent_contract::contract::delivery::*;
use team_agent_contract::contract::descriptor::ProviderDescriptor;
use team_agent_contract::contract::hooks::ProviderHooks;
use team_agent_contract::contract::probe::ProcessAliveEvidence;
use team_agent_contract::contract::types::*;
use team_agent_contract::host::clock::Clock;
use team_agent_contract::host::transport::*;
use team_agent_contract::host::{digest, HostError};
use team_agent_contract::providers::{agy, claude};
use team_agent_contract::runtime::delivery::*;
use team_agent_contract::runtime::probes::ProtocolRequirement;

const MESSAGE: &str = "message-one";
/// Rows a scrolled box still shows; every payload row here is shorter than the box, so none wraps.
const VISIBLE: usize = 8;
const HUMAN: &str = "please refactor the parser first\nand keep the old tests\nthen show me the diff";

#[derive(Clone, Copy, Debug, PartialEq)]
enum Tui {
    Agy,
    Claude,
    /// Claude started with `--name m45-test`.
    ClaudeNamed,
}
use Tui::{Agy, Claude, ClaudeNamed};

/// The top border seen live on a named Claude seat whose brief had scrolled.
const LIVE_NAMED_BORDER: &str = "─── ↑ 4 more ──────────────────────────────────────────────────────── m45-test ─";

/// The hidden-row counts reported for each TUI.
fn counts(tui: Tui) -> &'static [usize] {
    match tui {
        Agy => &[4, 12],
        Claude => &[3, 6],
        ClaudeNamed => &[4],
    }
}

/// The live named border is 80 columns wide; the other screens are 120.
fn width(tui: Tui) -> usize {
    if tui == ClaudeNamed { 80 } else { 120 }
}

fn rule(tui: Tui) -> String {
    "─".repeat(width(tui))
}

/// The box's top border: `mark`, the line, and the session name when there is one.
fn top_border(tui: Tui, mark: &str) -> String {
    let name = if tui == ClaudeNamed { " m45-test ─" } else { "" };
    format!("{mark}{}{name}", "─".repeat(width(tui) - mark.chars().count() - name.chars().count()))
}

fn indented(rows: &str) -> String {
    rows.lines().map(|row| if row.is_empty() { "\n".into() } else { format!("  {row}\n") }).collect()
}

/// A whole screen: `history`, the row above the box, the box between its borders, the footer.
fn screen(tui: Tui, history: &str, above: &str, top: &str, input: &str) -> String {
    let (banner, footer) = match tui {
        Agy => ("                Antigravity CLI 1.5.22", "team-agent-seat team_fixture session="),
        Claude | ClaudeNamed => (" ▐▛███▛█   Claude Code v2.1.354", "  ⏵⏵ bypass permissions on (shift+tab to cycle)"),
    };
    format!("{banner}\n\n{history}\n\n{above}\n{top}\n{input}\n{}\n{footer}\n", rule(tui))
}

fn empty(tui: Tui) -> String {
    empty_after(tui, "")
}

/// The empty box below `earlier` turns.
fn empty_after(tui: Tui, earlier: &str) -> String {
    screen(tui, earlier, "", &top_border(tui, ""), if tui == Agy { ">" } else { "❯\u{a0}" })
}

/// The box holding an input whose first `hidden` rows are scrolled away above `tail`.
fn scrolled(tui: Tui, hidden: usize, tail: &str) -> String {
    scrolled_after(tui, "", hidden, tail)
}

/// The scrolled box below `earlier` turns.
fn scrolled_after(tui: Tui, earlier: &str, hidden: usize, tail: &str) -> String {
    let tail = indented(tail);
    let tail = tail.trim_end_matches('\n');
    match tui {
        Agy => screen(tui, earlier, "", &rule(tui), &format!("> ↑ {hidden} more lines\n{tail}")),
        Claude | ClaudeNamed => screen(tui, earlier, "", &top_border(tui, &format!("─── ↑ {hidden} more ")), tail),
    }
}

/// The visible end of `text` when its box hides `hidden` rows.
fn tail(text: &str, hidden: usize) -> String {
    text.lines().skip(hidden).collect::<Vec<_>>().join("\n")
}

/// `text` as a submitted turn in the history.
fn turn(tui: Tui, text: &str) -> String {
    let (first, rest) = text.split_once('\n').unwrap();
    format!("{} {first}\n{}\n", if tui == Agy { ">" } else { "❯" }, indented(rest))
}

/// After Enter: the turn below the `earlier` ones, the model working, the box empty.
fn submitted(tui: Tui, earlier: &str, text: &str) -> String {
    let (busy, input) = match tui {
        Agy => ("✻  Generating...", ">"),
        Claude | ClaudeNamed => ("✽ Thinking… (3s · thinking)", "❯\u{a0}"),
    };
    screen(tui, &format!("{earlier}{}", turn(tui, text)), busy, &top_border(tui, ""), input)
}

/// Message text that makes the rendered payload exactly `hidden + VISIBLE` rows: the header, two
/// blank rows and the token row are added around it.
fn brief(hidden: usize) -> String {
    (1..=hidden + VISIBLE - 4).map(|n| format!("{n}. check item {n} and note the result")).collect::<Vec<_>>().join("\n")
}

fn payload(hidden: usize) -> String {
    envelope(MESSAGE, &brief(hidden)).rendered().to_owned()
}

/// A permission dialog tall enough to scroll, quoting this very message above its choices.
fn dialog(tui: Tui, hidden: usize) -> String {
    let quoted = format!("{}\n\nDo you want to proceed?\n❯ 1. Yes\n  2. No\n\nEsc to cancel", tail(&payload(hidden), hidden));
    scrolled(tui, hidden, &quoted)
}

fn seat(tui: Tui) -> TargetReceipt {
    let mut target = target();
    let (provider, harness) = if tui == Agy { (agy::ID, "agy") } else { (claude::ID, "claude") };
    target.provider = ProviderId::new(provider).unwrap();
    target.native.harness = harness.into();
    target.native.ui = "tui".into();
    target.native.platform = Platform::MacOs;
    target
}

/// Runs `use_it` with the provider's own descriptor, hooks, profile id and policy.
fn with_provider<R>(tui: Tui, use_it: impl FnOnce(&'static ProviderDescriptor, ProviderHooks<'_>, &'static str, Digest) -> R) -> R {
    match tui {
        Agy => {
            let adapter = agy::AgyAdapter::new(agy::McpStdio {
                executable: "/owned/candidate".into(), arguments: vec!["contract-mcp".into()], environment: Default::default(),
            }).unwrap();
            use_it(&agy::AGY_DESCRIPTOR, adapter.hooks(), agy::interaction::PROFILE, agy::interaction::POLICY)
        }
        Claude | ClaudeNamed => {
            let adapter = claude::ClaudeAdapter::new(claude::McpStdio {
                executable: "/owned/candidate".into(), arguments: vec!["contract-mcp".into()], environment: Default::default(),
            }).unwrap();
            use_it(&claude::CLAUDE_DESCRIPTOR, adapter.hooks(), claude::interaction::PROFILE, claude::interaction::POLICY)
        }
    }
}

// ------------------------------------------------------------------------------- the executor

/// The seat's pane: `before` until the paste, `pasted` until a key, then the submitted turn below
/// the `earlier` ones.
struct Pane {
    inner: FakeTransport,
    tui: Tui,
    earlier: String,
    before: String,
    pasted: String,
}
impl PhysicalTransport for Pane {
    fn acquire_lane(&mut self, target: &TargetReceipt) -> Result<Box<dyn InputLease>, HostError> {
        self.inner.acquire_lane(target)
    }
    fn validate_target(&mut self, target: &TargetReceipt, clock: &dyn Clock, deadline: Duration) -> Result<ProcessAliveEvidence, HostError> {
        self.inner.validate_target(target, clock, deadline)
    }
    fn capture(&mut self, target: &TargetReceipt, clock: &dyn Clock, deadline: Duration, freshness: Duration) -> Result<HostCapture, HostError> {
        let mut capture = self.inner.capture(target, clock, deadline, freshness)?;
        capture.text = match self.inner.pasted.first() {
            None => self.before.clone(),
            Some(_) if self.inner.keys.is_empty() => self.pasted.clone(),
            Some(bytes) => submitted(self.tui, &self.earlier, std::str::from_utf8(bytes).unwrap()),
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

/// One ordinary send of `brief(hidden)` through the shared executor.
/// Returns (pastes, keys, disposition) and the report for diagnostics.
fn send(tui: Tui, hidden: usize, earlier: &str, before: String, pasted: String) -> ((usize, Vec<PhysicalKey>, InjectionDisposition), String) {
    let target = seat(tui);
    let operation = Operation::OrdinarySend;
    let envelope = envelope(MESSAGE, &brief(hidden));
    let input = PreparedInput::business(&envelope);
    let attempt = AttemptId::new("attempt-one").unwrap();
    let clock = FakeClock::default();
    let proto = protocol(&target, clock.now());
    let mut pane = Pane { inner: FakeTransport::new(target.clone(), "single", MESSAGE), tui, earlier: earlier.into(), before, pasted };
    let mut journal = MemoryJournal::default();
    let report = with_provider(tui, |descriptor, hooks, profile_id, policy_sha256| {
        let evidence = CapabilityEvidence {
            provider: target.provider.clone(),
            native: target.native.clone(),
            profile_id: profile_id.into(),
            policy_sha256,
            candidate_sha256: target.candidate_sha256,
            evidence_sha256: policy_sha256,
            kind: target.evidence_kind,
            operation,
            channel: Channel::Tmux,
        };
        let policy = resolve_submit_policy(
            descriptor,
            &hooks,
            &PolicyRequest {
                provider: target.provider.as_str(),
                native: &target.native,
                profile_id,
                operation,
                channel: Channel::Tmux,
                evidence: &evidence,
                required_evidence_kind: target.evidence_kind,
                candidate_sha256: target.candidate_sha256,
            },
        )
        .expect("the provider's profile resolves for the fixture seat");
        deliver_envelope(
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
        )
    });
    let detail = format!("{report:?}");
    ((pane.inner.pasted.len(), pane.inner.keys, report.disposition), detail)
}

fn assert_submitted_once(tui: Tui) {
    for &hidden in counts(tui) {
        assert_submitted_once_after(tui, hidden, "");
    }
}

fn assert_submitted_once_after(tui: Tui, hidden: usize, earlier: &str) {
    let pasted = scrolled_after(tui, earlier, hidden, &tail(&payload(hidden), hidden));
    let (outcome, report) = send(tui, hidden, earlier, empty_after(tui, earlier), pasted);
    assert_eq!(
        outcome,
        (1, vec![PhysicalKey::Enter], InjectionDisposition::NativeAccepted),
        "{tui:?}: a brief with {hidden} rows scrolled away is this attempt's paste: one paste, one Enter, accepted; {report}"
    );
}

/// After the paste the screen shows something that is not this attempt's input: no key.
fn assert_no_enter_after_paste(tui: Tui, hidden: usize, pasted: String, what: &str) {
    let ((pastes, keys, disposition), report) = send(tui, hidden, "", empty(tui), pasted);
    assert_eq!((pastes, keys), (1, vec![]), "{tui:?}: {what}: no Enter; {report}");
    assert_ne!(disposition, InjectionDisposition::NativeAccepted, "{tui:?}: {what}; {report}");
}

/// The screen already holds something before the paste: nothing is typed at all.
fn assert_nothing_typed(tui: Tui, before: String, what: &str) {
    let hidden = counts(tui)[0];
    let own = scrolled(tui, hidden, &tail(&payload(hidden), hidden));
    let ((pastes, keys, disposition), report) = send(tui, hidden, "", before, own);
    assert_eq!((pastes, keys), (0, vec![]), "{tui:?}: {what}: no paste and no key; {report}");
    assert_ne!(disposition, InjectionDisposition::NativeAccepted, "{tui:?}: {what}; {report}");
}

fn other_token(hidden: usize) -> String {
    tail(&payload(hidden), hidden).replace(&format!("[team-agent-token:{MESSAGE}]"), "[team-agent-token:message-two]")
}

#[test]
fn r_agy_scrolled_brief_is_submitted_with_one_enter() {
    assert_submitted_once(Agy);
}

#[test]
fn r_claude_scrolled_brief_is_submitted_with_one_enter() {
    assert_submitted_once(Claude);
}

#[test]
fn r_named_claude_scrolled_brief_is_submitted_with_one_enter() {
    assert_eq!(top_border(ClaudeNamed, "─── ↑ 4 more "), LIVE_NAMED_BORDER, "the drawn border is the live one");
    assert_submitted_once(ClaudeNamed);
}

/// The rows the box shows may already be in the history: a brief sent again, or another brief with
/// the same closing paragraph. The fresh token is what tells the new paste apart.
#[test]
fn r_a_scrolled_brief_ending_like_an_earlier_one_is_submitted_with_one_enter() {
    for tui in [Agy, Claude, ClaudeNamed] {
        for &hidden in counts(tui) {
            let same = payload(hidden).replace(&format!("[team-agent-token:{MESSAGE}]"), "[team-agent-token:message-zero]");
            let same_ending = same.replace("1. check item 1 and note the result\n", "first read the parser notes\n");
            assert_ne!(same, same_ending);
            for earlier in [same, same_ending] {
                assert_submitted_once_after(tui, hidden, &turn(tui, &earlier));
            }
        }
    }
}

#[test]
fn g_a_scrolled_box_showing_other_input_after_the_paste_gets_no_enter() {
    for tui in [Agy, Claude, ClaudeNamed] {
        for &hidden in counts(tui) {
            assert_no_enter_after_paste(tui, hidden, scrolled(tui, hidden, &other_token(hidden)), "another message's token");
            assert_no_enter_after_paste(tui, hidden, scrolled(tui, hidden, HUMAN), "a human draft without a token");
        }
    }
}

#[test]
fn g_a_scrolled_box_already_holding_input_is_never_typed_into() {
    for tui in [Agy, Claude, ClaudeNamed] {
        for &hidden in counts(tui) {
            assert_nothing_typed(tui, scrolled(tui, hidden, &tail(&payload(hidden), hidden)), "this token was already on screen");
            assert_nothing_typed(tui, scrolled(tui, hidden, &other_token(hidden)), "an older message left unsubmitted");
            assert_nothing_typed(tui, scrolled(tui, hidden, HUMAN), "a human's unsent draft");
        }
    }
}

#[test]
fn g_a_claude_dialog_with_a_scrolled_border_is_never_answered() {
    for tui in [Claude, ClaudeNamed] {
        for &hidden in counts(tui) {
            assert_no_enter_after_paste(tui, hidden, dialog(tui, hidden), "a dialog opened over the paste");
            assert_nothing_typed(tui, dialog(tui, hidden), "a dialog is open");
        }
    }
}

// ------------------------------------------------------------------------------ the screen reader

/// Whether the provider's reader calls `text` this attempt's paste, given the pre-paste screen.
fn seen(tui: Tui, hidden: usize, before: String, text: String, after_step: Option<StepKind>) -> bool {
    let target = seat(tui);
    let scope = |sequence: u64| target.scope(sequence, Duration::from_millis(sequence * 100), Duration::from_secs(2), "fixture");
    let payload = payload(hidden);
    // The executor hands the reader the body between the header row and the token row.
    let (_, body) = payload.split_once('\n').unwrap();
    let (body, _) = body.rsplit_once('\n').unwrap();
    let observed = with_provider(tui, |_, hooks, profile_id, _| {
        hooks.interaction.require("H6").unwrap().interpret_with_body(&CaptureFrame {
            scope: scope(2),
            text,
            cwd: Some("/owned/cwd".into()),
            input: Some(InputShape {
                sha256: digest(payload.as_bytes()),
                bytes: payload.len(),
                lines: payload.lines().count(),
                first_line: payload.lines().next().unwrap().into(),
            }),
            baseline: Some(CaptureBaseline { scope: scope(1), text: before }),
            profile_id: profile_id.into(),
            operation: Operation::OrdinarySend,
            message: Some(MessageId::new(MESSAGE).unwrap()),
            attempt: Some(AttemptId::new("attempt-one").unwrap()),
            after_step,
            paste_latch: PasteLatch::NeverSeen,
        }, Some(body.trim()))
    });
    let seen = matches!(observed.paste_latch, PasteLatch::Seen { .. });
    if seen {
        assert_eq!(
            (observed.surface, observed.current_message.as_ref().map(MessageId::as_str), observed.current_attempt.as_ref().map(AttemptId::as_str)),
            (InputSurface::ComposerContainsPaste, Some(MESSAGE), Some("attempt-one")),
            "{tui:?}: a recognized paste is input in the box, bound to this message and attempt"
        );
    }
    seen
}

#[test]
fn r_the_scrolled_paste_is_seen_only_on_its_own_attempt() {
    for tui in [Agy, Claude, ClaudeNamed] {
        for &hidden in counts(tui) {
            let own = scrolled(tui, hidden, &tail(&payload(hidden), hidden));
            let paste = Some(StepKind::Paste);
            assert!(seen(tui, hidden, empty(tui), own.clone(), paste), "{tui:?} ↑ {hidden}: own token on the last visible row");
            assert!(!seen(tui, hidden, empty(tui), own.clone(), None), "{tui:?} ↑ {hidden}: nothing was pasted yet");
            assert!(!seen(tui, hidden, own.clone(), own.clone(), paste), "{tui:?} ↑ {hidden}: the token was there before the paste");
            assert!(!seen(tui, hidden, scrolled(tui, hidden, HUMAN), own, paste), "{tui:?} ↑ {hidden}: the hidden rows hold a human's draft");
            assert!(!seen(tui, hidden, empty(tui), scrolled(tui, hidden, &other_token(hidden)), paste), "{tui:?} ↑ {hidden}: another token");
            let typed_after = format!("{}\nwait, not yet", tail(&payload(hidden), hidden));
            assert!(!seen(tui, hidden, empty(tui), scrolled(tui, hidden, &typed_after), paste), "{tui:?} ↑ {hidden}: a human typed after the token");
        }
    }
}
