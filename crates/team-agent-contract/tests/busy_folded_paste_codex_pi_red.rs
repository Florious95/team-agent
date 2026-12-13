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
    AfterEnterTimedOut,
    AfterEnterLate,
    AfterEnterFailure,
    AfterEnterBrokenPipe,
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
    grok_preview_rows(&[pasted.lines().next().unwrap(), "…", pasted.lines().last().unwrap()])
}

fn grok_preview_rows(rows: &[&str]) -> String {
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
struct Pane<F = fn(Stage<'_>) -> String> {
    inner: FakeTransport,
    before: Before,
    screens: F,
}

impl<F: Fn(Stage<'_>) -> String> PhysicalTransport for Pane<F> {
    fn acquire_lane(&mut self, target: &TargetReceipt) -> Result<Box<dyn InputLease>, HostError> {
        self.inner.acquire_lane(target)
    }
    fn validate_target(&mut self, target: &TargetReceipt, clock: &dyn Clock, deadline: Duration) -> Result<ProcessAliveEvidence, HostError> {
        self.inner.validate_target(target, clock, deadline)
    }
    fn capture(&mut self, target: &TargetReceipt, clock: &dyn Clock, deadline: Duration, freshness: Duration) -> Result<HostCapture, HostError> {
        if !self.inner.keys.is_empty() {
            use team_agent_contract::host::HostErrorKind;
            // A subcommand can start in budget but finish on the deadline.
            if matches!(self.before, Before::AfterEnterTimedOut | Before::AfterEnterLate) {
                clock.sleep(deadline.saturating_sub(clock.now()));
            }
            let kind = match self.before {
                Before::AfterEnterDeadline => Some(HostErrorKind::Deadline),
                Before::AfterEnterTimedOut => Some(HostErrorKind::Io(std::io::ErrorKind::TimedOut)),
                Before::AfterEnterFailure => Some(HostErrorKind::Unknown),
                Before::AfterEnterBrokenPipe => Some(HostErrorKind::Io(std::io::ErrorKind::BrokenPipe)),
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
    send_prepared(leaf, before, screens, &envelope("message-one", &long_brief()))
}

fn send_prepared<F: Fn(Stage<'_>) -> String>(
    leaf: &Leaf<'_>, before: Before, screens: F, envelope: &PreparedEnvelope,
) -> (InjectionReport, Pane<F>) {
    inject(leaf, before, screens, Operation::OrdinarySend, &PreparedInput::business(envelope))
}

fn inject<F: Fn(Stage<'_>) -> String>(
    leaf: &Leaf<'_>, before: Before, screens: F, operation: Operation, input: &PreparedInput,
) -> (InjectionReport, Pane<F>) {
    let mut target = target();
    target.provider = ProviderId::new(leaf.id).unwrap();
    target.native.harness = leaf.harness.into();
    target.native.ui = "tui".into();
    target.native.platform = Platform::MacOs;
    target.native_session = leaf.session.map(|id| NativeSessionId::new(id).unwrap());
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
    let attempt = AttemptId::new("attempt-one").unwrap();
    let clock = FakeClock::default();
    let proto = protocol(&target, clock.now());
    let mut pane = Pane { inner: FakeTransport::new(target.clone(), "single", "message-one"), before, screens };
    let mut journal = MemoryJournal::default();
    let report = deliver_envelope(
        &mut pane,
        InjectionRequest {
            target: &target,
            input,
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

// Grok Build 1.0.106 at 120x40: one unboxed ❯ turn, not a row per message.
// The clock stays in the title row. The next row can complete a long title,
// or hold just the beginning of the body. Neither view shows the token.
const PRIOR_TURN: &str = "     ❯ Team Agent message from fixture-sender:          9:00 AM\n\n       Check the previous batch of invoices. …";
const TAKEN_TURN: &str = "     ❯ Team Agent message from fixture-sender:          9:00 AM\n\n       Review the latest batch of invoices. …";

fn native_grok(stage: Stage<'_>, prior: &str, taken: &str) -> String {
    let clip = |s: &str, n: usize| if s.len() > n { format!("{}…", &s[..n]) } else { s.to_owned() };
    match stage {
        Stage::Before(b) => grok_screen(prior, b != Before::Idle, ""),
        Stage::Pasted(b, text) => {
            let title = clip(text.lines().next().unwrap(), 83);
            let preview = grok_preview_rows(&[&title, "", text.lines().nth(2).unwrap(), "…", text.lines().last().unwrap()]);
            grok_screen(&format!("{prior}\n{preview}"), b != Before::Idle, &format!("[Pasted: {} lines]", text.lines().count()))
        }
        Stage::Entered(Before::BusyQueuesOwnRow, text, 1) => {
            let queued = grok_row(&clip(text.lines().next().unwrap(), 98), text.lines().count());
            grok_screen(&format!("{prior}\n{queued}\n{GROK_BUSY}\n{GROK_FOOTER}"), false, "")
        }
        Stage::Entered(..) => grok_screen(taken, true, ""),
    }
}

fn check_native_grok(before: Before, prior: &str, taken: &str, task: Option<String>, accepted: bool) {
    let envelope = PreparedEnvelope::from_logical(&LogicalEnvelope {
        message: MessageId::new("message-one").unwrap(),
        sender: SeatId::new("fixture-sender").unwrap(),
        task,
        content: format!("Review the latest batch of invoices.\n{}", long_brief()),
    }).unwrap();
    with_grok(|leaf| {
        let (report, pane) = send_prepared(leaf, before, |s| native_grok(s, prior, taken), &envelope);
        assert_eq!(pane.inner.pasted, [envelope.rendered().as_bytes()]);
        let keys = if before == Before::Idle { 1 } else { 2 };
        assert_eq!(pane.inner.keys, vec![PhysicalKey::Enter; keys], "only the owned queue gets a second Enter");
        let receipt = report.business_receipt().unwrap();
        let facts: Vec<_> = receipt.events.iter().filter_map(|event| match event {
            DeliveryEvent::NativeAcceptance { message, attempt, .. } => Some((message, attempt)),
            _ => None,
        }).collect();
        if accepted {
            assert_eq!(report.disposition, InjectionDisposition::NativeAccepted, "one current Grok turn: {taken}");
            assert_eq!(receipt.effect_floor, DeliveryEffect::Submitted);
            assert_eq!(facts, [(&receipt.message, &receipt.attempt)]);
        } else {
            assert_eq!(report.disposition, InjectionDisposition::Unresolved, "no attributable Grok turn: {taken}");
            assert_eq!(receipt.effect_floor, DeliveryEffect::MayHaveSubmitted);
            assert!(facts.is_empty());
        }
    });
}

fn check_wrapped_grok(before: Before, matching: bool) {
    let task = format!("{}end", "task12-".repeat(14));
    let title = format!("Team Agent message from fixture-sender for {task}:");
    let (first, rest) = title.split_at(99);
    let continuation = if matching { rest } else { "another-task:" };
    let taken = format!("     ❯ {first}   9:00 AM\n       {continuation}\n        …");
    check_native_grok(before, "", &taken, Some(task), matching);
}

#[test]
fn idle_grok_takes_one_turn_with_a_wrapped_title() {
    check_wrapped_grok(Before::Idle, true);
}

#[test]
fn busy_grok_takes_one_turn_with_a_wrapped_title() {
    check_wrapped_grok(Before::BusyQueuesOwnRow, true);
}

#[test]
fn grok_does_not_credit_a_wrapped_title_with_a_foreign_continuation() {
    for before in [Before::Idle, Before::BusyQueuesOwnRow] {
        check_wrapped_grok(before, false);
    }
}

#[test]
fn grok_takes_a_new_two_row_turn_without_an_earlier_title() {
    for before in [Before::Idle, Before::BusyQueuesOwnRow] {
        check_native_grok(before, "", TAKEN_TURN, None, true);
    }
}

#[test]
fn idle_grok_takes_a_matching_body_when_the_previous_turn_scrolls_out() {
    check_native_grok(Before::Idle, PRIOR_TURN, TAKEN_TURN, None, true);
}

#[test]
fn busy_grok_takes_a_matching_body_when_the_previous_turn_scrolls_out() {
    check_native_grok(Before::BusyQueuesOwnRow, PRIOR_TURN, TAKEN_TURN, None, true);
}

#[test]
fn grok_does_not_credit_a_repaint_or_another_body_after_scrolling() {
    for before in [Before::Idle, Before::BusyQueuesOwnRow] {
        check_native_grok(before, TAKEN_TURN, TAKEN_TURN, None, false);
        check_native_grok(before, TAKEN_TURN, &TAKEN_TURN.replace("9:00", "9:01"), None, false);
        check_native_grok(before, PRIOR_TURN, &TAKEN_TURN.replace("invoices", "orders"), None, false);
        check_native_grok(before, "", &format!("{TAKEN_TURN}\n\n{TAKEN_TURN}"), None, false);
    }
}

#[test]
fn grok_does_not_credit_a_matching_title_quoted_by_another_turn() {
    let other = format!("     ❯ Team Agent message from another-sender:          9:00 AM\n\n       {GROK_FIRST} …");
    for before in [Before::Idle, Before::BusyQueuesOwnRow] {
        check_native_grok(before, "", &other, None, false);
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

fn codex_session_screen(stage: Stage<'_>, border: &str) -> String {
    let id = "01a13e52-77d5-7580-81cc-2f5d4749aba1";
    let prompt = format!("› {CODEX_EMPTY}");
    let (history, editor) = match stage {
        Stage::Before(Before::IdleDraftBelow) => (String::new(), format!("›\n  unsent\n  {id}")),
        Stage::Before(Before::Busy) => (CODEX_WORKING.into(), prompt),
        Stage::Before(_) => (String::new(), prompt),
        Stage::Pasted(_, text) => (String::new(), turn("› ", text)),
        Stage::Entered(_, "/exit", _) => return "Session closed".into(),
        Stage::Entered(_, text, _) => (format!("{}\n\n{CODEX_WORKING}", turn("› ", text)), prompt),
    };
    format!("  >_ OpenAI Codex (v0.177.3)\n     /owned/cwd\n{history}\n{border}\n{editor}\n{border}\n  {id}\n  ← for agents · ? for shortcuts   ⚠ 1 warning · f2 to view\n")
}

fn borderless_codex(stage: Stage<'_>) -> String {
    codex_session_screen(stage, "")
}

fn exit_input() -> PreparedInput {
    PreparedInput::control(
        OperationId::new("stop-one").unwrap(),
        &team_agent_contract::contract::fork::NativeControl::Exit,
        &codex::interaction::CONTROLS[0],
    ).unwrap()
}

fn check_first_message(screen: fn(Stage<'_>) -> String) {
    with_codex(|leaf| {
        let message = PreparedInput::business(&envelope("message-one", "Reply to leader with OK."));
        let (report, pane) = inject(leaf, Before::Idle, screen, Operation::FirstBusiness, &message);
        assert_eq!(report.disposition, InjectionDisposition::NativeAccepted, "empty native editor: {:?}", report.problems);
        assert_eq!(pane.inner.pasted, [message.bytes()]);
        assert_eq!(pane.inner.keys, [PhysicalKey::Enter]);
    });
}

fn check_idle_exit(screen: fn(Stage<'_>) -> String) {
    with_codex(|leaf| {
        let (report, pane) = inject(leaf, Before::Idle, screen, Operation::Stop, &exit_input());
        // Only the physical host can attest process exit; here we require the actual submission.
        assert_eq!(report.counts.initial.confirmed, 1, "idle exit withheld: {:?}", report.problems);
        assert_eq!(pane.inner.pasted, [b"/exit".as_slice()]);
        assert_eq!(pane.inner.staged_modes, [PasteMode::DirectTyping]);
        assert_eq!(pane.inner.keys, [PhysicalKey::Enter]);
    });
}

#[test]
fn bordered_codex_first_message_and_idle_stop_control() {
    fn bordered(stage: Stage<'_>) -> String { codex_session_screen(stage, &rule()) }
    check_first_message(bordered);
    check_idle_exit(bordered);
}

#[test]
fn borderless_codex_first_message_reaches_history_exactly_once() {
    check_first_message(borderless_codex);
}

#[test]
fn borderless_codex_idle_stop_submits_its_native_exit_once() {
    check_idle_exit(borderless_codex);
}

#[test]
fn borderless_codex_never_overwrites_drafts_or_exits_a_busy_turn() {
    with_codex(|leaf| {
        let message = PreparedInput::business(&envelope("message-one", "New task"));
        for (before, operation, input) in [
            (Before::IdleDraftBelow, Operation::FirstBusiness, message),
            (Before::IdleDraftBelow, Operation::Stop, exit_input()),
            (Before::Busy, Operation::Stop, exit_input()),
        ] {
            let (report, pane) = inject(leaf, before, borderless_codex, operation, &input);
            assert!(pane.inner.pasted.is_empty() && pane.inner.keys.is_empty(), "{report:?}");
        }
    });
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
fn grok_does_not_submit_a_replacement_capsule_with_the_same_line_count() {
    // Grok 1.0.106: successive 16-line drafts show identical composer labels.
    // The closed preview, not that label, distinguishes two turns by one sender.
    with_grok(|leaf| {
        let (report, pane) = send_on_screen(leaf, Before::Busy, |stage| match stage {
            Stage::Entered(before, text, _) => {
                let replacement = text.replace("message-one", "message-two");
                assert_ne!(replacement, text);
                grok(Stage::Pasted(before, &replacement))
            }
            other => grok(other),
        });
        assert_eq!(pane.inner.pasted.len(), 1);
        assert_eq!(
            pane.inner.keys,
            [PhysicalKey::Enter],
            "the preview now belongs to message-two; a second Enter would submit that draft"
        );
        assert_ne!(report.disposition, InjectionDisposition::NativeAccepted);
    });
}

#[test]
fn grok_does_not_submit_a_user_draft_that_replaced_the_folded_paste() {
    with_grok(|leaf| {
        let (_, pane) = send_on_screen(leaf, Before::Idle, |stage| match stage {
            Stage::Entered(before, text, _) => {
                let draft = vec!["My unsent notes"; text.lines().count()].join("\n");
                grok(Stage::Pasted(before, &draft))
            }
            other => grok(other),
        });
        assert_eq!(pane.inner.pasted.len(), 1);
        assert_eq!(
            pane.inner.keys,
            [PhysicalKey::Enter],
            "a same-size draft with neither the sender nor the message marker is not a stuck send"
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

fn check_post_submit_failure(before: Before, code: &'static str) {
    with_grok(|leaf| {
        let (report, pane) = send(leaf, before);
        assert_eq!(pane.inner.pasted.len(), 1);
        assert_eq!(pane.inner.keys, [PhysicalKey::Enter]);
        assert_eq!(report.disposition, InjectionDisposition::Unresolved);
        let receipt = report.business_receipt().unwrap();
        assert_eq!(receipt.effect_floor, DeliveryEffect::MayHaveSubmitted);
        assert!(!receipt.events.iter().any(|event| matches!(event, DeliveryEvent::NativeAcceptance { .. })));
        assert_eq!(receipt.failure, Some(ContractError::Invalid(code)));
        assert_eq!(report.problems[0].code, code);
    });
}

#[test]
fn post_submit_timeout_and_capture_error_are_distinguishable_without_another_key() {
    check_post_submit_failure(Before::AfterEnterDeadline, "observation-deadline");
    check_post_submit_failure(Before::AfterEnterFailure, "capture-failed");
    check_post_submit_failure(Before::AfterEnterBrokenPipe, "capture-failed");
}

#[test]
fn a_capture_timing_out_at_the_observation_deadline_is_not_a_failed_capture() {
    check_post_submit_failure(Before::AfterEnterTimedOut, "observation-deadline");
}

#[test]
fn a_taken_turn_first_observed_outside_the_capture_budget_is_not_credited() {
    check_post_submit_failure(Before::AfterEnterLate, "observation-deadline");
}

#[test]
fn g_a_busy_codex_seat_with_a_draft_below_an_empty_prompt_row_never_gets_an_enter() {
    with_codex(|leaf| assert_never_entered(leaf, Before::BusyDraftBelow, "holding a draft on its continuation row"));
}

#[test]
fn g_a_busy_pi_seat_with_a_scrolled_editor_never_gets_an_enter() {
    with_pi(|leaf| assert_never_entered(leaf, Before::BusyScrolled, "whose editor is scrolled"));
}
