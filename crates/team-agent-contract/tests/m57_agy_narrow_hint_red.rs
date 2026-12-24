//! M57: in a pane narrower than its mode hint, agy 1.5.22 cuts the hint and ends it with "...", one
//! column short of the pane. That row is an empty composer. Any other text ending in "..." is a
//! draft. Controlled frames through the public screen readers; no real provider runs.
//!
//! `r_*` cases are RED on ef4e167a; `g_*` cases are guards that stay green.
#![cfg(unix)]
#![allow(clippy::unwrap_used)]
use std::time::Duration;
use team_agent_contract::contract::{delivery::*, probe::*, types::*};
use team_agent_contract::host::digest;
use team_agent_contract::providers::agy::{interaction::surface, server_name, AgyAdapter, McpStdio, PROFILES};

/// The one hint whose cut form was read from the real CLI.
const HINT: &str = "Auto mode: edits & safe commands auto-approved (shift+tab to cycle)";
const HEADER: &str = "Team Agent message from leader:";

/// The composer row the CLI draws for `hint` in a pane too narrow for it.
fn cut(hint: &str, columns: usize) -> String {
    format!("> {}...", hint.chars().take(columns - 6).collect::<String>())
}

fn identity() -> InstanceIdentity {
    InstanceIdentity {
        scope: ScopeId::new("scope").unwrap(),
        seat: SeatId::new("worker").unwrap(),
        instance: InstanceId::new("instance").unwrap(),
        generation: Generation(1),
    }
}

fn screen(columns: usize, history: &str, above: &str, composer: &str) -> String {
    let rule = "─".repeat(columns);
    format!(
        "  Antigravity CLI 1.5.22\n\n{history}\n{above}\n{rule}\n{composer}\n{rule}\nteam-agent-seat {} session=\n",
        server_name(&identity())
    )
}

/// A row that is exactly one column narrower than its pane, so only its text can tell it apart.
fn fitted(composer: &str) -> InputSurface {
    surface(&screen(composer.chars().count() + 1, "", "", composer))
}

fn observe(operation: Operation, after: StepKind, baseline: String, now: String) -> InteractionObservation {
    let scope = |sequence: u64| EvidenceScope {
        identity: identity(),
        endpoint: "/owned/tmux.sock".into(),
        pane: "%0".into(),
        binding: "owned".into(),
        session: None,
        sequence,
        observed_at: Duration::from_millis(sequence * 100),
        valid_for: Duration::from_secs(2),
        source: "controlled-fixture".into(),
    };
    let business = operation != Operation::Stop;
    let mcp = McpStdio { executable: "/fake/candidate".into(), arguments: vec![], environment: Default::default() };
    AgyAdapter::new(mcp).unwrap().hooks().interaction.require("H6").unwrap().interpret(&CaptureFrame {
        scope: scope(2),
        text: now,
        cwd: Some("/owned/cwd".into()),
        input: business.then(|| InputShape { sha256: digest(b"input"), bytes: 90, lines: 3, first_line: HEADER.into() }),
        baseline: Some(CaptureBaseline { scope: scope(1), text: baseline }),
        profile_id: PROFILES[0].id.into(),
        operation,
        message: business.then(|| MessageId::new("message-1").unwrap()),
        attempt: Some(AttemptId::new("attempt-1").unwrap()),
        after_step: Some(after),
        paste_latch: PasteLatch::NeverSeen,
    })
}

#[test]
fn r_the_auto_hint_cut_to_its_pane_is_an_empty_composer_at_every_width() {
    // The whole hint needs 70 columns; 7 is the narrowest pane that still shows a letter of it.
    let wrong: Vec<_> = (7..70)
        .map(|columns| (columns, surface(&screen(columns, "", "", &cut(HINT, columns)))))
        .filter(|(_, seen)| *seen != InputSurface::ComposerReady)
        .collect();
    assert!(wrong.is_empty(), "the cut hint is nobody's draft: {wrong:?}");
}

#[test]
fn r_a_working_agy_with_a_cut_hint_reads_busy_not_as_a_draft() {
    assert_eq!(surface(&screen(64, "> earlier task", "✻  Generating...", &cut(HINT, 64))), InputSurface::Busy);
}

#[test]
fn r_a_paste_and_an_exit_typed_over_a_cut_hint_belong_to_this_attempt() {
    let empty = || screen(64, "", "", &cut(HINT, 64));
    let pasted = observe(Operation::FirstBusiness, StepKind::Paste, empty(), screen(64, "", "", "> [Pasted text #1 +3 lines]"));
    assert!(matches!(pasted.paste_latch, PasteLatch::Seen { .. }), "business paste: {:?}", pasted.paste_latch);
    let exit = observe(Operation::Stop, StepKind::Paste, empty(), screen(64, "", "", "> /exit"));
    assert_eq!(exit.paste_latch, PasteLatch::Seen { native_identity: "/exit".into() }, "stop");
}

#[test]
fn g_the_whole_hint_and_a_bare_prompt_stay_empty() {
    for composer in [format!("> {HINT}"), ">".to_owned()] {
        assert_eq!(surface(&screen(120, "", "", &composer)), InputSurface::ComposerReady, "{composer:?}");
    }
}

#[test]
fn g_text_that_is_not_the_start_of_the_hint_is_a_draft_even_at_the_exact_width() {
    for text in [
        "Auto mode: explain what it approves...",
        "please keep this...",
        "auto mode: edits & safe commands...",
        " Auto mode: edits & safe...",
        "Auto mode: edits & safe commands auto-denied (shift...",
        "Auto mode: edits & safe commands",
        "Auto mode: edits & safe commands..",
        "Auto mode: edits & safe commands…",
    ] {
        assert_eq!(fitted(&format!("> {text}")), InputSurface::ComposerContainsPaste, "{text:?}");
    }
}

#[test]
fn g_nothing_but_dots_and_a_whole_hint_with_dots_added_are_drafts() {
    for composer in ["> ...".to_owned(), format!("> {HINT}...")] {
        assert_eq!(fitted(&composer), InputSurface::ComposerContainsPaste, "{composer:?}");
    }
}

#[test]
fn g_a_cut_hint_that_does_not_end_one_column_before_the_edge_is_a_draft() {
    let row = cut(HINT, 64);
    for columns in [60, 63, 65, 66, 120] {
        assert_eq!(surface(&screen(columns, "", "", &row)), InputSurface::ComposerContainsPaste, "{columns} columns");
    }
}

#[test]
fn g_a_cut_hint_with_a_second_row_is_a_draft() {
    let composer = format!("{}\n  and one more line", cut(HINT, 64));
    assert_eq!(surface(&screen(64, "", "", &composer)), InputSurface::ComposerContainsPaste);
}

#[test]
fn g_a_cut_hint_nobody_has_measured_is_a_draft() {
    // Invented wording: the point is that an unknown hint is not guessed at.
    for hint in ["Plan mode: research only, no edits (shift+tab to cycle)", "Manual mode: every command asks first (shift+tab to cycle)"] {
        assert_eq!(surface(&screen(44, "", "", &cut(hint, 44))), InputSurface::ComposerContainsPaste, "{hint:?}");
    }
}
