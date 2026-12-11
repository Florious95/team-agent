//! A long Team message sent to a busy Codex or Pi seat is still pasted once and submitted with one
//! Enter. Busy-submit Category 1: the executor never waits for the recipient to go idle. A long
//! paste folds (Codex: `[Pasted Content N chars]` over 1000 characters; Pi: `[paste #N +L lines]`
//! over ten lines), so only a proven-empty composer before the paste makes the placeholder this
//! attempt's own. A busy composer counts as empty only when the whole composer is shown empty and
//! closed (Codex: the closing rule; Pi: both editor rulers, not scrolled). A busy composer holding a
//! draft below an empty prompt row, or a scrolled Pi editor, never gets an Enter.
//!
//! Grok folds every multi-line paste to `[Pasted: N lines]` under a closed preview box, and it is
//! busy-submit Category 2 with a seat whose busy queue shows its own marker: the first Enter is
//! pressed whether idle or busy, and one more only when its own marker follows it (a folded capsule
//! still in the composer after that Enter is one). Its boxed composer is read through the closing
//! `╰ … Grok …` border, so a busy row above an empty box is a proven-empty composer. When Grok
//! queues a folded message it shows its footer and a row `#<n> <first line> (+<lines - 1> lines)`,
//! never the token; that new row is the message's own queued marker.
//!
//! Frames follow tmux 120x40 captures of Codex 0.174.0 (`• Working (… • esc to interrupt)` above a
//! rule-boxed composer), Pi 1.4 (the working status embedded in the editor's top ruler) and Grok
//! Build with grok-4.5 (`⠙ <tool>… [↓][stop]` above the boxed composer, the paste preview box
//! above it), with the workspace path replaced.
//!
//! `r_*` cases are RED before the fix; `g_*` cases are guards that stay green.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod physical_support;
use physical_support::*;
use std::time::Duration;

use team_agent_contract::contract::delivery::*;
use team_agent_contract::contract::descriptor::ProviderDescriptor;
use team_agent_contract::contract::hooks::ProviderHooks;
use team_agent_contract::contract::probe::ProcessAliveEvidence;
use team_agent_contract::contract::session::NativeSessionId;
use team_agent_contract::contract::types::*;
use team_agent_contract::host::clock::Clock;
use team_agent_contract::host::transport::*;
use team_agent_contract::host::HostError;
use team_agent_contract::providers::{codex, grok_build, pi};
use team_agent_contract::runtime::delivery::*;
use team_agent_contract::runtime::probes::ProtocolRequirement;

/// The recipient's screen before this send.
#[derive(Clone, Copy, PartialEq)]
enum Before {
    Idle,
    IdleDraftBelow,
    AfterEnterDeadline,
    AfterEnterFailure,
    Busy,
    /// Busy, with an empty prompt row and a draft on the composer's continuation row.
    BusyDraftBelow,
    /// Busy, with Pi's editor scrolled so that only empty rows show.
    BusyScrolled,
    /// Busy, and Grok keeps the folded capsule in its composer after the first Enter.
    BusySwallowsFirstEnter,
    /// Busy; after the first Enter Grok queues the folded message: its footer and a new row
    /// `#1 <first line> (+<lines - 1> lines)`, never the token.
    BusyQueuesOwnRow,
    /// Busy; after the first Enter the only new queue row belongs to another message.
    BusyQueuesOtherRow,
    /// Busy with a matching queue row (and footer) already queued before this send; the first
    /// Enter adds no new row.
    BusyOwnRowAlreadyQueued,
    /// Busy; after the first Enter the own row shows but no queue footer.
    BusyQueuesWithoutFooter,
}

/// What the pane shows at each stage of the send: before the paste, after it, and after the n-th
/// key.
enum Stage<'a> {
    Before(Before),
    Pasted(Before, &'a str),
    Entered(Before, &'a str, usize),
}

fn rule() -> String {
    "─".repeat(120)
}

/// The full turn as the provider draws it in history once submitted.
fn turn(prefix: &str, text: &str) -> String {
    text.lines().enumerate().map(|(i, line)| if i == 0 { format!("{prefix}{line}") } else { format!("  {line}") }).collect::<Vec<_>>().join("\n")
}

const CODEX_WORKING: &str = "• Working (7s • esc to interrupt) · 1 background terminal running · /ps to view · /stop to close";
const CODEX_EMPTY: &str = "Ask Codex to do anything";

/// Codex 0.174.0: header, history, the status row, then the composer between two identical rules.
fn codex_screen(history: &str, busy: bool, composer: &[&str]) -> String {
    let status = if busy { CODEX_WORKING } else { "" };
    let rows = composer.iter().enumerate().map(|(i, row)| if i == 0 { format!("› {row}") } else { format!("  {row}") }).collect::<Vec<_>>().join("\n");
    format!(
        "  >_ OpenAI Codex (v0.174.0)\n     /owned/cwd\n  permissions: YOLO mode\n\n{history}\n\n{status}\n{}\n{rows}\n{}\n  GPT-5.6-Luna xhigh · /owned/cwd\n  ← for agents · ? for shortcuts\n",
        rule(),
        rule()
    )
}

fn codex(stage: Stage<'_>) -> String {
    let earlier = "› Count the lines of every file.\n\n• Ran wc -l proj/f1.txt";
    match stage {
        Stage::Before(Before::Idle) => codex_screen(earlier, false, &[CODEX_EMPTY]),
        Stage::Before(Before::IdleDraftBelow) => codex_screen(earlier, false, &["", "my unsent continuation"]),
        Stage::Before(Before::BusyDraftBelow) => codex_screen(earlier, true, &["", "half-typed user draft"]),
        Stage::Before(_) => codex_screen(earlier, true, &[CODEX_EMPTY]),
        Stage::Pasted(before, pasted) => {
            let placeholder = format!("[Pasted Content {} chars]", pasted.chars().count());
            let busy = before != Before::Idle;
            if before == Before::BusyDraftBelow {
                codex_screen(earlier, busy, &[&placeholder, "half-typed user draft"])
            } else {
                codex_screen(earlier, busy, &[&placeholder])
            }
        }
        Stage::Entered(_, pasted, _) => codex_screen(&format!("{earlier}\n\n{}", turn("› ", pasted)), true, &[CODEX_EMPTY]),
    }
}

/// Pi 1.4: banner, history, the editor between its two rulers (the working status embedded in
/// the top ruler), then the footer.
fn pi_screen(history: &str, top: &str, editor: &[&str]) -> String {
    let rows: String = editor.iter().map(|row| format!("{row}\n")).collect();
    format!(
        " pi v1.4.0\n [Extensions]\n   team-agent-mcp.ts\n\n{history}\n\n{top}\n{rows}{}\ngpt-5.6-luna · xhigh · 2%/272k · 95% · $0.00                                                                          ws\n",
        rule()
    )
}

fn pi_working(extra: &str) -> String {
    let head = format!("── ⠦ Working... (↓ 15 tokens · 1m 48s) {extra}");
    format!("{head}{}", "─".repeat(120usize.saturating_sub(head.chars().count())))
}

fn pi(stage: Stage<'_>) -> String {
    let earlier = " Count the lines of every file.\n\n wc -l proj/f1.txt";
    match stage {
        Stage::Before(Before::Idle) => pi_screen(earlier, &rule(), &[""]),
        Stage::Before(Before::BusyScrolled) => pi_screen(earlier, &pi_working("── ↑ 2 more "), &[""]),
        Stage::Before(_) => pi_screen(earlier, &pi_working(""), &[]),
        Stage::Pasted(before, pasted) => {
            let top = match before {
                Before::Idle => rule(),
                Before::BusyScrolled => pi_working("── ↑ 2 more "),
                _ => pi_working(""),
            };
            pi_screen(earlier, &top, &[&format!("[paste #1 +{} lines]", pasted.lines().count())])
        }
        Stage::Entered(_, pasted, _) => pi_screen(&format!("{earlier}\n\n{}", turn(" ", pasted)), &pi_working(""), &[]),
    }
}

const GROK_BUSY: &str = "  ⠙ Sleep 90s then echo TASK4-DONE… 35s                                          40s ⇣20.6k [↓][stop]";

/// Grok Build: the header row, history, the status row, then the boxed composer closed by its
/// model border.
fn grok_screen(history: &str, busy: bool, input: &str) -> String {
    let status = if busy { GROK_BUSY } else { "" };
    format!(
        " /owned/cwd   1.3K / 256K │ [Dashboard]\n{history}\n\n{status}\n ╭{}╮\n │ ❯ {input:<114} │\n ╰{} Grok 4.5 (xhigh) · always-approve ─╯\n\n Ctrl+.:shortcuts\n",
        "─".repeat(118),
        "─".repeat(84)
    )
}

/// The closed native preview box Grok draws above its composer for a folded paste: the payload's
/// first line, an elision, and its last line (the token).
fn grok_preview(pasted: &str) -> String {
    let rows = [pasted.lines().next().unwrap(), "…", pasted.lines().last().unwrap()];
    let caption = " paste again or double-click to expand ";
    let mut text = format!("                ╭{}╮\n", "─".repeat(86));
    for row in rows {
        text.push_str(&format!("                │ {row:<84} │\n"));
    }
    text.push_str(&format!("                ╰─{caption}{}╯", "─".repeat(85 - caption.chars().count())));
    text
}

/// Grok's queue footer, and its queue row for a folded message: the first line and how many more
/// lines follow, never the token.
const GROK_FOOTER: &str = "   Queued · Enter to send now";
fn grok_row(first: &str, lines: usize) -> String {
    format!("   #1 {first} (+{} lines)", lines - 1)
}
/// The long brief's envelope: its first line and its line count.
const GROK_FIRST: &str = "Team Agent message from fixture-sender:";
const GROK_LINES: usize = 16;

fn grok(stage: Stage<'_>) -> String {
    let earlier = "    Count the lines of every file.                                          2:01 AM\n\n    ◈ Exploring 1 search, ran 1 command";
    // What the history shows before this send: an identical message may already be queued.
    let history = |before: Before| match before {
        Before::BusyOwnRowAlreadyQueued => format!("{earlier}\n{}\n{GROK_FOOTER}", grok_row(GROK_FIRST, GROK_LINES)),
        _ => earlier.to_owned(),
    };
    let pasted = |before: Before, text: &str| {
        grok_screen(&format!("{}\n{}", history(before), grok_preview(text)), before != Before::Idle, &format!("[Pasted: {} lines]", text.lines().count()))
    };
    // After the first Enter on a busy seat: the composer is empty and Grok shows its queue.
    let queued = |before: Before, text: &str| {
        let own = grok_row(text.lines().next().unwrap(), text.lines().count());
        let rows = match before {
            Before::BusyQueuesOwnRow => format!("\n{own}\n{GROK_FOOTER}"),
            Before::BusyQueuesOtherRow => format!("\n{}\n{GROK_FOOTER}", grok_row("Please also count the lines of every file in the other folder.", 16)),
            Before::BusyQueuesWithoutFooter => format!("\n{own}"),
            _ => String::new(),
        };
        grok_screen(&format!("{}{rows}", history(before)), true, "")
    };
    // Submitted: the message is a new unboxed transcript turn, with its first line timestamped.
    let taken = |before: Before, text: &str| {
        let turn = text.lines().enumerate().map(|(i, line)| if i == 0 { format!("    {line}          2:02 AM") } else { format!("    {line}") }).collect::<Vec<_>>().join("\n");
        grok_screen(&format!("{earlier}\n\n{turn}"), before != Before::Idle, "")
    };
    match stage {
        Stage::Before(before) => grok_screen(&history(before), before != Before::Idle, ""),
        Stage::Pasted(before, text) => pasted(before, text),
        Stage::Entered(Before::BusySwallowsFirstEnter, text, 1) => pasted(Before::BusySwallowsFirstEnter, text),
        Stage::Entered(
            before @ (Before::BusyQueuesOwnRow | Before::BusyQueuesOtherRow | Before::BusyOwnRowAlreadyQueued | Before::BusyQueuesWithoutFooter),
            text,
            1,
        ) => queued(before, text),
        Stage::Entered(before, text, _) => taken(before, text),
    }
}

/// The seat's pane: the stage frames above, driven by what the shared executor has done.
struct Pane {
    inner: FakeTransport,
    before: Before,
    screens: fn(Stage<'_>) -> String,
}

impl PhysicalTransport for Pane {
    fn acquire_lane(&mut self, target: &TargetReceipt) -> Result<Box<dyn InputLease>, HostError> {
        self.inner.acquire_lane(target)
    }
    fn validate_target(&mut self, target: &TargetReceipt, clock: &dyn Clock, deadline: Duration) -> Result<ProcessAliveEvidence, HostError> {
        self.inner.validate_target(target, clock, deadline)
    }
    fn capture(&mut self, target: &TargetReceipt, clock: &dyn Clock, deadline: Duration, freshness: Duration) -> Result<HostCapture, HostError> {
        if !self.inner.keys.is_empty() {
            use team_agent_contract::host::HostErrorKind;
            let kind = match self.before {
                Before::AfterEnterDeadline => Some(HostErrorKind::Deadline),
                Before::AfterEnterFailure => Some(HostErrorKind::Unknown),
                _ => None,
            };
            if let Some(kind) = kind { return Err(HostError::new("post-submit capture", kind)); }
        }
        let mut capture = self.inner.capture(target, clock, deadline, freshness)?;
        let pasted = self.inner.pasted.first().map(|bytes| String::from_utf8(bytes.clone()).unwrap());
        capture.text = match pasted.as_deref() {
            None => (self.screens)(Stage::Before(self.before)),
            Some(text) if self.inner.keys.is_empty() => (self.screens)(Stage::Pasted(self.before, text)),
            Some(text) => (self.screens)(Stage::Entered(self.before, text, self.inner.keys.len())),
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

/// One provider leaf as the runtime resolves it.
struct Leaf<'a> {
    id: &'static str,
    harness: &'static str,
    descriptor: &'static ProviderDescriptor,
    hooks: ProviderHooks<'a>,
    profile: &'static str,
    policy: Digest,
    screens: fn(Stage<'_>) -> String,
    /// The native session the seat is bound to, when its folded-paste ownership names it.
    session: Option<&'static str>,
}

fn mcp_executable() -> std::path::PathBuf {
    "/owned/candidate".into()
}

/// A long brief: sixteen lines and more than 1000 characters, so every leaf folds it.
fn long_brief() -> String {
    (1..=12).map(|n| format!("Step {n}: count the lines of every file in group {n} with wc -l, keep a running total, and note anything unusual.")).collect::<Vec<_>>().join("\n")
}

/// One ordinary Team send of the long brief through the shared executor, with the leaf's own
/// descriptor, profile and reader, to a seat whose screen reads `before`.
fn send(leaf: &Leaf<'_>, before: Before) -> (InjectionReport, Pane) {
    send_on_screen(leaf, before, leaf.screens)
}

fn send_on_screen(leaf: &Leaf<'_>, before: Before, screens: fn(Stage<'_>) -> String) -> (InjectionReport, Pane) {
    let mut target = target();
    target.provider = ProviderId::new(leaf.id).unwrap();
    target.native.harness = leaf.harness.into();
    target.native.ui = "tui".into();
    target.native.platform = Platform::MacOs;
    target.native_session = leaf.session.map(|id| NativeSessionId::new(id).unwrap());
    let operation = Operation::OrdinarySend;
    let evidence = CapabilityEvidence {
        provider: target.provider.clone(),
        native: target.native.clone(),
        profile_id: leaf.profile.into(),
        policy_sha256: leaf.policy,
        candidate_sha256: target.candidate_sha256,
        evidence_sha256: leaf.policy,
        kind: target.evidence_kind,
        operation,
        channel: Channel::Tmux,
    };
    let policy = resolve_submit_policy(
        leaf.descriptor,
        &leaf.hooks,
        &PolicyRequest {
            provider: target.provider.as_str(),
            native: &target.native,
            profile_id: leaf.profile,
            operation,
            channel: Channel::Tmux,
            evidence: &evidence,
            required_evidence_kind: target.evidence_kind,
            candidate_sha256: target.candidate_sha256,
        },
    )
    .expect("the leaf's profile resolves for the fixture seat");
    let envelope = envelope("message-one", &long_brief());
    let input = PreparedInput::business(&envelope);
    let attempt = AttemptId::new("attempt-one").unwrap();
    let clock = FakeClock::default();
    let proto = protocol(&target, clock.now());
    let mut pane = Pane { inner: FakeTransport::new(target.clone(), "single", "message-one"), before, screens };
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

fn with_codex<R>(run: impl FnOnce(&Leaf<'_>) -> R) -> R {
    let adapter = codex::CodexAdapter::new(codex::McpStdio { executable: mcp_executable(), arguments: vec!["contract-mcp".into()], environment: Default::default() }).unwrap();
    run(&Leaf {
        id: codex::ID,
        harness: "codex",
        descriptor: &codex::CODEX_DESCRIPTOR,
        hooks: adapter.hooks(),
        profile: codex::interaction::PROFILE,
        policy: codex::interaction::POLICY,
        screens: codex,
        session: None,
    })
}

fn with_pi<R>(run: impl FnOnce(&Leaf<'_>) -> R) -> R {
    let adapter = pi::PiAdapter::new(pi::McpStdio { executable: mcp_executable(), arguments: vec!["contract-mcp".into()], environment: Default::default() }).unwrap();
    run(&Leaf {
        id: pi::ID,
        harness: "pi",
        descriptor: &pi::PI_DESCRIPTOR,
        hooks: adapter.hooks(),
        profile: pi::interaction::PROFILE,
        policy: pi::interaction::POLICY,
        screens: pi,
        session: None,
    })
}

fn with_grok<R>(run: impl FnOnce(&Leaf<'_>) -> R) -> R {
    let adapter = grok_build::GrokAdapter::new(grok_build::McpStdio { executable: mcp_executable(), arguments: vec!["contract-mcp".into()], environment: Default::default() }).unwrap();
    run(&Leaf {
        id: "grok_build",
        harness: "grok-build",
        descriptor: &grok_build::GROK_BUILD_DESCRIPTOR,
        hooks: adapter.hooks(),
        profile: grok_build::interaction::PROFILE,
        policy: grok_build::interaction::POLICY,
        screens: grok,
        session: Some("1a021870-30bc-4a89-984c-f61fab7b5269"),
    })
}

// The old title scrolls away; a distinct earlier reply stays above the new turn.
fn grok_scrolled(stage: Stage<'_>, taken: bool) -> String {
    let anchor = "    Previous reply is complete.";
    let old = format!("    {GROK_FIRST}           9:00 AM\n{anchor}");
    match stage {
        Stage::Before(b) => grok_screen(&old, b != Before::Idle, ""),
        Stage::Pasted(b, text) => grok_screen(&format!("{old}\n{}", grok_preview(text)),
            b != Before::Idle, &format!("[Pasted: {} lines]", text.lines().count())),
        Stage::Entered(b, text, _) => {
            let history = if taken {
                format!("{anchor}\n    {}           9:01 AM", text.lines().next().unwrap())
            } else { old };
            grok_screen(&history, b != Before::Idle, "")
        }
    }
}

#[test]
fn grok_scrolled_own_turn_is_confirmed_with_or_without_a_progress_row() {
    for before in [Before::Idle, Before::Busy] {
        with_grok(|leaf| {
            for (render, expected) in [
                ((|s| grok_scrolled(s, false)) as fn(Stage<'_>) -> String, InjectionDisposition::Unresolved),
                ((|s| grok_scrolled(s, true)) as fn(Stage<'_>) -> String, InjectionDisposition::NativeAccepted),
            ] {
                let (report, pane) = send_on_screen(leaf, before, render);
                assert_eq!((pane.inner.pasted.len(), pane.inner.keys, report.disposition),
                    (1, vec![PhysicalKey::Enter], expected), "busy={}", before == Before::Busy);
            }
        });
    }
}

fn assert_one_paste_one_enter_accepted(leaf: &Leaf<'_>, before: Before, state: &str) {
    let (report, pane) = send(leaf, before);
    assert_eq!(
        (pane.inner.pasted.len(), pane.inner.keys.clone(), report.disposition),
        (1, vec![PhysicalKey::Enter], InjectionDisposition::NativeAccepted),
        "a {} seat {state} gets one folded paste and exactly one Enter, accepted from history; the \
         executor never waits for idle; report={report:?}",
        leaf.id
    );
}

fn assert_never_entered(leaf: &Leaf<'_>, before: Before, state: &str) {
    let (report, pane) = send(leaf, before);
    assert_eq!(
        pane.inner.keys.clone(),
        Vec::<PhysicalKey>::new(),
        "a {} seat {state} is not a proven-empty composer, so the folded paste is never owned or \
         submitted; report={report:?}",
        leaf.id
    );
}

#[test]
fn r_a_busy_codex_seat_gets_one_folded_paste_and_one_enter() {
    with_codex(|leaf| assert_one_paste_one_enter_accepted(leaf, Before::Busy, "working with an empty, closed composer"));
}

#[test]
fn r_a_busy_pi_seat_gets_one_folded_paste_and_one_enter() {
    with_pi(|leaf| assert_one_paste_one_enter_accepted(leaf, Before::Busy, "working with an empty editor between its rulers"));
}

#[test]
fn r_a_busy_grok_seat_gets_one_folded_paste_and_its_first_enter() {
    with_grok(|leaf| assert_one_paste_one_enter_accepted(leaf, Before::Busy, "running a tool with an empty, closed composer"));
}

#[test]
fn r_a_busy_grok_seat_that_keeps_the_capsule_after_the_first_enter_gets_exactly_one_more() {
    with_grok(|leaf| {
        let (report, pane) = send(leaf, Before::BusySwallowsFirstEnter);
        assert_eq!(
            (pane.inner.pasted.len(), pane.inner.keys.clone(), report.disposition),
            (1, vec![PhysicalKey::Enter, PhysicalKey::Enter], InjectionDisposition::NativeAccepted),
            "Category 2: a busy grok_build seat gets one folded paste and its first Enter; the capsule \
             still in the composer after it is its own marker, so exactly one more Enter takes the \
             message in; report={report:?}"
        );
    });
}

#[test]
fn r_a_busy_grok_seat_whose_folded_message_is_queued_gets_its_second_enter_from_the_queue_row() {
    with_grok(|leaf| {
        let (report, pane) = send(leaf, Before::BusyQueuesOwnRow);
        assert_eq!(
            (pane.inner.pasted.len(), pane.inner.keys.clone(), report.disposition),
            (1, vec![PhysicalKey::Enter, PhysicalKey::Enter], InjectionDisposition::NativeAccepted),
            "Category 2: after the first Enter Grok queues the folded message under its footer as \
             `#1 <first line> (+<lines - 1> lines)`, which is this message's own queued marker, so \
             exactly one more Enter sends it now; report={report:?}"
        );
    });
}

fn assert_grok_first_enter_only(before: Before, state: &str) {
    with_grok(|leaf| {
        let (report, pane) = send(leaf, before);
        assert_eq!(
            (pane.inner.pasted.len(), pane.inner.keys.clone()),
            (1, vec![PhysicalKey::Enter]),
            "a busy grok_build seat {state} has no queued marker of its own, so it never gets a \
             second Enter; report={report:?}"
        );
    });
}

#[test]
fn g_a_queue_row_of_another_message_never_adds_a_second_enter() {
    assert_grok_first_enter_only(Before::BusyQueuesOtherRow, "whose only new queue row is another message's");
}

#[test]
fn g_a_matching_queue_row_already_queued_before_the_send_never_adds_a_second_enter() {
    assert_grok_first_enter_only(Before::BusyOwnRowAlreadyQueued, "that gains no new queue row");
}

#[test]
fn g_a_queue_row_without_the_queue_footer_never_adds_a_second_enter() {
    assert_grok_first_enter_only(Before::BusyQueuesWithoutFooter, "that shows no queue footer");
}

#[test]
fn g_an_idle_grok_seat_gets_one_folded_paste_and_one_enter() {
    with_grok(|leaf| assert_one_paste_one_enter_accepted(leaf, Before::Idle, "that is idle"));
}

#[test]
fn g_an_idle_codex_seat_gets_one_folded_paste_and_one_enter() {
    with_codex(|leaf| assert_one_paste_one_enter_accepted(leaf, Before::Idle, "that is idle"));
}

#[test]
fn g_an_idle_pi_seat_gets_one_folded_paste_and_one_enter() {
    with_pi(|leaf| assert_one_paste_one_enter_accepted(leaf, Before::Idle, "that is idle"));
}

#[test]
fn idle_codex_continuation_draft_is_not_a_blank_editor() {
    with_codex(|leaf| {
        let (report, pane) = send(leaf, Before::IdleDraftBelow);
        assert!(pane.inner.pasted.is_empty() && pane.inner.keys.is_empty(),
            "existing draft: pasted={}, keys={:?}, disposition={:?}", pane.inner.pasted.len(), pane.inner.keys, report.disposition);
    });
}

#[test]
fn post_submit_timeout_and_capture_error_are_distinguishable_without_another_key() {
    with_grok(|leaf| {
        let diagnosis = |before| {
            let (report, pane) = send(leaf, before);
            assert_eq!(pane.inner.pasted.len(), 1);
            assert_eq!(pane.inner.keys, [PhysicalKey::Enter]);
            assert_eq!(report.disposition, InjectionDisposition::Unresolved);
            report.problems.iter().map(|p| p.code).collect::<Vec<_>>()
        };
        let timeout = diagnosis(Before::AfterEnterDeadline);
        let failed = diagnosis(Before::AfterEnterFailure);
        assert!(!timeout.is_empty() && !failed.is_empty());
        assert_ne!(timeout, failed, "deadline and I/O failure collapsed to one diagnostic");
    });
}

#[test]
fn g_a_busy_codex_seat_with_a_draft_below_an_empty_prompt_row_never_gets_an_enter() {
    with_codex(|leaf| assert_never_entered(leaf, Before::BusyDraftBelow, "holding a draft on its continuation row"));
}

#[test]
fn g_a_busy_pi_seat_with_a_scrolled_editor_never_gets_an_enter() {
    with_pi(|leaf| assert_never_entered(leaf, Before::BusyScrolled, "whose editor is scrolled"));
}
