//! Controlled H6 fixtures based on R6/R7 folded composer/transcript captures.
//! These do not execute Cursor or prove live acceptance timing/tool consumption.
//! Shared guards, one-Enter execution and Kiro correlation remain unchanged.
use std::time::Duration;
use team_agent_contract::contract::{delivery::*, hooks::InteractionHook, probe::*, session::NativeSessionId, types::*};
use team_agent_contract::providers::cursor::{interaction::{PROFILE, PROFILES}, CursorAdapter, McpStdio};

const BLOCK: &str = "[Pasted text #1 +145 lines]";
fn adapter() -> CursorAdapter {
    CursorAdapter::new(McpStdio {
        executable: "/owned/candidate".into(), arguments: vec!["contract-mcp".into()], environment: Default::default(),
    }).unwrap()
}
fn screen(history: &str, input: &str) -> String {
    format!("Cursor Agent\nv2026.10.01-e373342\n{history}\n\n  → {input}  \n\nGPT-5.6 Luna 272K Extra High  Run Everything\n/owned/cwd\n")
}
fn scope(sequence: u64) -> EvidenceScope {
    EvidenceScope {
        identity: InstanceIdentity {
            scope: ScopeId::new("scope").unwrap(), seat: SeatId::new("worker").unwrap(),
            instance: InstanceId::new("instance-1").unwrap(), generation: Generation(1),
        },
        endpoint: "/owned/tmux.sock".into(), pane: "%0".into(), binding: "binding-1".into(),
        session: Some(NativeSessionId::new("12345678-1234-1234-1234-123456789012").unwrap()),
        sequence, observed_at: Duration::from_millis(100 * sequence), valid_for: Duration::from_secs(2),
        source: "fixture-owned-capture".into(),
    }
}
fn frame() -> CaptureFrame {
    CaptureFrame {
        scope: scope(2), text: screen("", &format!("^[{BLOCK}")),
        cwd: None, input: None,
        baseline: Some(CaptureBaseline { scope: scope(1), text: screen("", "Plan, search, build anything") }),
        profile_id: PROFILE.into(), operation: Operation::FirstBusiness,
        message: Some(MessageId::new("message-1").unwrap()), attempt: Some(AttemptId::new("attempt-1").unwrap()),
        // Production supplies this only along the confirmed-action capture path.
        after_step: Some(StepKind::Paste), paste_latch: PasteLatch::NeverSeen,
    }
}
fn assert_unseen(frame: &CaptureFrame) {
    let observed = adapter().interpret(frame);
    assert_eq!(observed.paste_latch, PasteLatch::NeverSeen);
    assert!(observed.current_message.is_none() && observed.current_attempt.is_none());
    assert_ne!(observed.surface, InputSurface::NativeAccepted);
}
fn seen_frame() -> CaptureFrame {
    let mut frame = frame();
    frame.paste_latch = adapter().interpret(&frame).paste_latch;
    assert!(matches!(frame.paste_latch, PasteLatch::Seen { .. }));
    frame.scope = scope(3);
    frame
}
fn token(frame: &CaptureFrame) -> String {
    format!("[team-agent-token:{}]", frame.message.as_ref().unwrap().as_str())
}

#[test]
fn fresh_folded_block_uses_an_attempt_receipt_not_a_claim_of_visible_token() {
    for input in [BLOCK.to_string(), format!("^[{BLOCK}")] {
        let mut frame = frame(); frame.text = screen("", &input);
        let observed = adapter().interpret(&frame);
        assert_eq!(observed.surface, InputSurface::ComposerContainsPaste);
        assert_eq!(observed.current_message, frame.message);
        assert_eq!(observed.current_attempt, frame.attempt);
        let PasteLatch::Seen { ref native_identity } = observed.paste_latch else { panic!("must latch owned fold") };
        assert!(native_identity.starts_with("cursor-owned-folded-paste-v1:"));
        assert_ne!(native_identity, &token(&frame));
        frame.paste_latch = observed.paste_latch.clone(); frame.scope = scope(3);
        assert_eq!(adapter().interpret(&frame).paste_latch, observed.paste_latch);
    }
    // Busy-submit Category 2: one initial Enter and at most one more, never a retry or confirmation.
    let policy = PROFILES[0].policy.require("fixture submit").unwrap();
    assert_eq!(policy.max_submit_keys, 2);
    assert_eq!(policy.retry_budget, RetryBudget::Never);
    assert!(policy.confirmation_steps.is_empty());
    assert!(policy.queue_flush.len() == 1 && policy.queue_flush[0].max_presses == 1 && policy.queue_flush[0].key == PhysicalKey::Enter);
}

#[test]
fn history_markers_do_not_authorize_input_and_old_message_tokens_still_refuse() {
    let mut frame = frame();
    frame.text = screen(&format!("old user text: {BLOCK}"), "Plan, search, build anything");
    assert_unseen(&frame);
    frame.text = screen("", BLOCK);
    frame.baseline.as_mut().unwrap().text = screen(BLOCK, "Plan, search, build anything");
    assert!(matches!(adapter().interpret(&frame).paste_latch, PasteLatch::Seen { .. }));
    frame.baseline.as_mut().unwrap().text = screen(&token(&frame), "Plan, search, build anything");
    assert_unseen(&frame);
}

#[test]
fn missing_paste_or_empty_baseline_evidence_cannot_latch_a_block() {
    for step in [None, Some(StepKind::InitialSubmit)] {
        let mut frame = frame(); frame.after_step = step; assert_unseen(&frame);
    }
    let mut missing = frame(); missing.baseline = None; assert_unseen(&missing);
    for before in [screen("", "old unsent text"), screen("", BLOCK), screen("⠘⠣ Working", "Plan, search, build anything"), "unknown shell".into()] {
        let mut frame = frame(); frame.baseline.as_mut().unwrap().text = before; assert_unseen(&frame);
    }
    let mut no_attempt = frame(); no_attempt.attempt = None; assert_unseen(&no_attempt);
    let mut no_message = frame(); no_message.message = None; assert_unseen(&no_message);
    let mut no_session = frame(); no_session.scope.session = None; assert_unseen(&no_session);
}

#[test]
fn malformed_blocks_extra_input_and_changed_footer_are_not_accepted() {
    for input in [
        "[Pasted text #0 +145 lines]", "[Pasted text #01 +145 lines]", "[Pasted text #1 +0 lines]",
        "[Pasted text #1 +145x lines]", "[Pasted text #1 +145 lines] extra",
        "prefix [Pasted text #1 +145 lines]", "[Pasted text #1 +145 lines][Pasted text #2 +3 lines]",
        "[Pasted text #1 +145 lines]\nextra editable line", "[Pasted text #18446744073709551616 +145 lines]",
    ] {
        let mut frame = frame(); frame.text = screen("", input); assert_unseen(&frame);
    }
    let mut frame = frame(); frame.text = frame.text.replace("/owned/cwd", "/other/cwd"); assert_unseen(&frame);
    frame.text = format!("Cursor Agent\nv2026.10.01-e373342\n→ {BLOCK}\n");
    frame.baseline.as_mut().unwrap().text = "Cursor Agent\nv2026.10.01-e373342\n→ Plan, search, build anything\n".into();
    assert_unseen(&frame);
}

#[test]
fn stale_or_different_subject_baselines_do_not_authorize_a_paste() {
    let original = frame();
    let mut cases = vec![];
    let mut changed = original.clone(); changed.baseline.as_mut().unwrap().scope.identity.generation = Generation(2); cases.push(changed);
    let mut changed = original.clone(); changed.baseline.as_mut().unwrap().scope.endpoint = "/other.sock".into(); cases.push(changed);
    let mut changed = original.clone(); changed.baseline.as_mut().unwrap().scope.pane = "%9".into(); cases.push(changed);
    let mut changed = original.clone(); changed.baseline.as_mut().unwrap().scope.binding = "other".into(); cases.push(changed);
    let mut changed = original.clone(); changed.baseline.as_mut().unwrap().scope.session = Some(NativeSessionId::new("other").unwrap()); cases.push(changed);
    let mut changed = original.clone(); changed.baseline.as_mut().unwrap().scope.sequence = changed.scope.sequence; cases.push(changed);
    let mut changed = original; changed.baseline.as_mut().unwrap().scope.observed_at = Duration::from_secs(10); cases.push(changed);
    for frame in cases { assert_unseen(&frame); }
}

#[test]
fn folded_receipts_cannot_be_reassigned_to_another_attempt_or_subject() {
    let original = seen_frame();
    let mut cases = vec![];
    let mut changed = original.clone(); changed.attempt = Some(AttemptId::new("other-attempt").unwrap()); cases.push(changed);
    let mut changed = original.clone(); changed.message = Some(MessageId::new("other-message").unwrap()); cases.push(changed);
    let mut changed = original.clone(); changed.operation = Operation::OrdinarySend; cases.push(changed);
    let mut changed = original.clone(); changed.scope.identity.generation = Generation(2); cases.push(changed);
    let mut changed = original.clone(); changed.scope.endpoint = "/other.sock".into(); cases.push(changed);
    let mut changed = original.clone(); changed.scope.pane = "%9".into(); cases.push(changed);
    let mut changed = original.clone(); changed.scope.binding = "other".into(); cases.push(changed);
    let mut changed = original; changed.scope.session = Some(NativeSessionId::new("other").unwrap()); cases.push(changed);
    for mut frame in cases {
        // Even if a new baseline is supplied for the new subject, the previous
        // opaque receipt must not be adopted by a fallback strategy.
        let mut baseline_scope = frame.scope.clone(); baseline_scope.sequence = 1;
        frame.baseline.as_mut().unwrap().scope = baseline_scope;
        let observed = adapter().interpret(&frame);
        assert!(observed.current_attempt.is_none() && observed.current_message.is_none());
        assert_ne!(observed.surface, InputSurface::NativeAccepted);
    }
}

#[test]
fn changing_the_current_block_or_step_never_refreshes_a_latch() {
    let mut frame = seen_frame(); frame.text = screen("", "[Pasted text #2 +145 lines]");
    let observed = adapter().interpret(&frame);
    assert_eq!(observed.paste_latch, frame.paste_latch);
    assert!(observed.current_message.is_none() && observed.current_attempt.is_none());
    frame = seen_frame(); frame.after_step = None;
    assert!(adapter().interpret(&frame).current_attempt.is_none());
}

#[test]
fn enter_with_visible_new_transcript_token_can_finish_the_folded_receipt() {
    let mut frame = seen_frame(); frame.after_step = Some(StepKind::InitialSubmit);
    frame.text = screen(&format!("{}\n⠘⠣ Working", token(&frame)), "Add a follow-up");
    let observed = adapter().interpret(&frame);
    assert_eq!(observed.surface, InputSurface::NativeAccepted);
    let PasteLatch::Seen { native_identity } = &frame.paste_latch else { unreachable!() };
    assert_eq!(observed.paste_latch, PasteLatch::Gone { native_identity: native_identity.clone() });
    assert_eq!(observed.current_attempt, frame.attempt);
    assert_eq!(observed.current_message, frame.message);
}

#[test]
fn disappearance_busy_or_token_still_in_composer_is_not_post_submit_acceptance() {
    let mut frame = seen_frame(); frame.after_step = Some(StepKind::InitialSubmit);
    for text in [
        screen("", "Add a follow-up"), screen("⠘⠣ Working", "Add a follow-up"),
        screen("", &token(&frame)), screen(&token(&frame), BLOCK),
    ] {
        frame.text = text;
        let observed = adapter().interpret(&frame);
        assert_ne!(observed.surface, InputSurface::NativeAccepted);
        assert_eq!(observed.paste_latch, frame.paste_latch);
        assert!(observed.current_message.is_none() && observed.current_attempt.is_none());
    }
    frame.after_step = Some(StepKind::Paste);
    frame.text = screen(&format!("{}\n⠘⠣ Working", token(&frame)), "Add a follow-up");
    assert_ne!(adapter().interpret(&frame).surface, InputSurface::NativeAccepted);
}

fn assert_latched_unaccepted(frame: &CaptureFrame) {
    let observed = adapter().interpret(frame);
    assert_ne!(observed.surface, InputSurface::NativeAccepted);
    assert_eq!(observed.paste_latch, frame.paste_latch);
    assert!(observed.current_message.is_none() && observed.current_attempt.is_none());
}

#[test]
fn submitted_folded_block_moves_to_new_transcript_with_hidden_token() {
    for operation in [Operation::FirstBusiness, Operation::OrdinarySend] {
        for prefix in ["", "^["] {
            for (status, input) in [
                ("", "Add a follow-up"),
                ("⠘⠣ Working", "Add a follow-up"),
                ("", "Add a follow-up  ctrl+c to stop"),
            ] {
                let mut frame = frame();
                frame.operation = operation;
                frame.paste_latch = adapter().interpret(&frame).paste_latch;
                frame.scope = scope(3);
                frame.after_step = Some(StepKind::InitialSubmit);
                frame.text = screen(&format!("{prefix}{BLOCK}\n{status}"), input)
                    .replace("Extra High  Run", "Extra High · 10.1%  Run");
                assert!(!frame.text.contains(&token(&frame)));
                let observed = adapter().interpret(&frame);
                assert_eq!(observed.surface, InputSurface::NativeAccepted);
                let PasteLatch::Seen { native_identity } = &frame.paste_latch else { panic!("owned paste required") };
                assert_eq!(observed.paste_latch, PasteLatch::Gone { native_identity: native_identity.clone() });
                assert_eq!(observed.current_message, frame.message);
                assert_eq!(observed.current_attempt, frame.attempt);
            }
        }
    }
}

#[test]
fn transferred_block_cannot_reuse_history_or_ambiguous_transcript_rows() {
    for history in [
        String::new(), "[Pasted text #2 +145 lines]".into(), "[Pasted text #1 +146 lines]".into(),
        format!("{BLOCK}\n^[{BLOCK}"), format!("{BLOCK}\n[Pasted text #2 +9 lines]"),
        format!("> {BLOCK}"), format!("quoted {BLOCK}"), format!("{BLOCK} trailing text"),
    ] {
        let mut frame = seen_frame();
        frame.after_step = Some(StepKind::InitialSubmit);
        frame.text = screen(&history, "Add a follow-up");
        assert_latched_unaccepted(&frame);
    }
    for old in [BLOCK.to_string(), format!("^[{BLOCK}"), format!("old inline {BLOCK}")] {
        let mut frame = seen_frame();
        frame.baseline.as_mut().unwrap().text = screen(&old, "Plan, search, build anything");
        frame.after_step = Some(StepKind::InitialSubmit);
        frame.text = screen(BLOCK, "Add a follow-up");
        assert_latched_unaccepted(&frame);
    }
}

#[test]
fn transferred_block_requires_empty_composer_and_preserved_footer_tail() {
    let mut frame = seen_frame();
    frame.after_step = Some(StepKind::InitialSubmit);
    for input in [
        BLOCK.to_string(), format!("^[{BLOCK}"), token(&frame), "unsent text".into(),
        "Add a follow-up\nextra editable line".into(),
        "Add a follow-up\n\nextra editable line".into(),
        format!("Add a follow-up\n\n{BLOCK}"),
    ] {
        frame.text = screen(BLOCK, &input);
        assert_latched_unaccepted(&frame);
    }
    for text in [
        screen(BLOCK, "Add a follow-up").replace("/owned/cwd", "/other/cwd"),
        screen(BLOCK, "Add a follow-up").replace("GPT-5.6", "extra row\nGPT-5.6"),
        format!("Cursor Agent\nv2026.10.01-e373342\n{BLOCK}\n→ Add a follow-up\n"),
    ] {
        frame.text = text;
        assert_latched_unaccepted(&frame);
    }
}

#[test]
fn transcript_transfer_requires_submit_phase_and_same_folded_receipt() {
    for step in [None, Some(StepKind::Paste), Some(StepKind::Confirmation), Some(StepKind::Retry)] {
        let mut frame = seen_frame();
        frame.after_step = step;
        frame.text = screen(BLOCK, "Add a follow-up");
        assert_latched_unaccepted(&frame);
    }
    let mut original = seen_frame();
    original.after_step = Some(StepKind::InitialSubmit);
    original.text = screen(BLOCK, "Add a follow-up");
    let mut cases = vec![];
    let mut changed = original.clone(); changed.attempt = Some(AttemptId::new("other-attempt").unwrap()); cases.push(changed);
    let mut changed = original.clone(); changed.message = Some(MessageId::new("other-message").unwrap()); cases.push(changed);
    let mut changed = original.clone(); changed.operation = Operation::OrdinarySend; cases.push(changed);
    let mut changed = original.clone(); changed.scope.identity.generation = Generation(2); cases.push(changed);
    let mut changed = original.clone(); changed.scope.endpoint = "/other.sock".into(); cases.push(changed);
    let mut changed = original.clone(); changed.scope.pane = "%9".into(); cases.push(changed);
    let mut changed = original.clone(); changed.scope.binding = "other".into(); cases.push(changed);
    let mut changed = original; changed.scope.session = Some(NativeSessionId::new("other").unwrap()); cases.push(changed);
    for mut frame in cases {
        let mut baseline_scope = frame.scope.clone(); baseline_scope.sequence = 1;
        frame.baseline.as_mut().unwrap().scope = baseline_scope;
        assert_latched_unaccepted(&frame);
    }
}

#[test]
fn ordinary_send_transfers_only_its_new_block_and_does_not_reuse_gone_receipts() {
    let next = "[Pasted text #2 +9 lines]";
    let mut frame = frame();
    frame.operation = Operation::OrdinarySend;
    frame.baseline.as_mut().unwrap().text = screen(BLOCK, "Add a follow-up");
    frame.text = screen(BLOCK, next);
    frame.paste_latch = adapter().interpret(&frame).paste_latch;
    assert!(matches!(frame.paste_latch, PasteLatch::Seen { .. }));
    frame.scope = scope(3);
    frame.after_step = Some(StepKind::InitialSubmit);
    frame.text = screen(&format!("{BLOCK}\n{next}"), "Add a follow-up");
    let observed = adapter().interpret(&frame);
    assert_eq!(observed.surface, InputSurface::NativeAccepted);
    assert!(matches!(observed.paste_latch, PasteLatch::Gone { .. }));
    frame.paste_latch = observed.paste_latch;
    frame.scope = scope(4);
    assert_latched_unaccepted(&frame);
    frame.paste_latch = PasteLatch::NeverSeen;
    assert_latched_unaccepted(&frame);
}

#[test]
fn model_answer_or_tool_activity_without_block_transfer_is_not_acceptance() {
    for history in [
        "123 × 45 = 5,535.",
        "team report_result\nError: Tool execution error",
        "Explored available MCP tools team · report_result\n⠘⠣ Working",
    ] {
        let mut frame = seen_frame();
        frame.after_step = Some(StepKind::InitialSubmit);
        frame.text = screen(history, "Add a follow-up");
        assert_latched_unaccepted(&frame);
    }
}

#[test]
fn transcript_transfer_requires_current_baseline_and_profile() {
    let mut original = seen_frame();
    original.after_step = Some(StepKind::InitialSubmit);
    original.text = screen(BLOCK, "Add a follow-up");
    let mut cases = vec![];
    let mut changed = original.clone(); changed.baseline = None; cases.push(changed);
    let mut changed = original.clone(); changed.profile_id = "other-profile".into(); cases.push(changed);
    let mut changed = original.clone(); changed.baseline.as_mut().unwrap().scope.sequence = 3; cases.push(changed);
    let mut changed = original.clone(); changed.baseline.as_mut().unwrap().scope.observed_at = Duration::from_secs(10); cases.push(changed);
    let mut changed = original.clone(); changed.baseline.as_mut().unwrap().scope.pane = "%9".into(); cases.push(changed);
    let mut changed = original; changed.baseline.as_mut().unwrap().text = screen("", "unsent baseline"); cases.push(changed);
    for frame in cases { assert_latched_unaccepted(&frame); }
}

// Controlled projections of the physical 2026.10.14 standalone-arrow capture
// (SHA256 11fcef68395beff484ecd0f24679563b149cf6163c85e9a3d0b946d2c26b40e6)
// and 2026.10.01 inline multiline editor. Only the measured layout is reused;
// these fixtures do not execute Cursor, inspect hidden state or prove timing.
fn visible_frame(standalone: bool) -> CaptureFrame {
    let mut frame = frame();
    let first = if standalone { "" } else { "controlled task" };
    frame.text = screen("", &format!("{first}\n    controlled continuation\n\n    {}", token(&frame)));
    frame
}
fn visible_seen_frame() -> CaptureFrame {
    let mut frame = visible_frame(true);
    frame.paste_latch = adapter().interpret(&frame).paste_latch;
    assert!(matches!(frame.paste_latch, PasteLatch::Seen { .. }));
    frame.scope = scope(3);
    frame
}

#[test]
fn inline_and_standalone_expanded_input_latch_only_the_current_attempt() {
    for standalone in [false, true] {
        let mut frame = visible_frame(standalone);
        let observed = adapter().interpret(&frame);
        assert_eq!(observed.surface, InputSurface::ComposerContainsPaste);
        assert_eq!(observed.current_message, frame.message);
        assert_eq!(observed.current_attempt, frame.attempt);
        let PasteLatch::Seen { ref native_identity } = observed.paste_latch else { panic!("owned visible input required") };
        assert!(native_identity.starts_with("cursor-owned-visible-paste-v2:"));
        frame.paste_latch = observed.paste_latch.clone();
        frame.scope = scope(3);
        assert_eq!(adapter().interpret(&frame).paste_latch, observed.paste_latch);
        frame.attempt = Some(AttemptId::new("different-attempt").unwrap());
        assert_latched_unaccepted(&frame);
    }
}

#[test]
fn expanded_token_is_not_consumed_until_confirmed_enter_and_transcript_transfer() {
    for operation in [Operation::FirstBusiness, Operation::OrdinarySend] {
        for status in ["", "⠘⠣ Working"] {
            let mut frame = visible_frame(true);
            frame.operation = operation;
            frame.paste_latch = adapter().interpret(&frame).paste_latch;
            frame.scope = scope(3);
            frame.text = screen(&format!("{}\n{status}", token(&frame)), "Add a follow-up");
            assert_latched_unaccepted(&frame); // Paste is not a submit receipt.
            frame.after_step = Some(StepKind::InitialSubmit);
            frame.text = frame.text.replace("Extra High  Run", "Extra High · 10.1%  Run");
            let observed = adapter().interpret(&frame);
            assert_eq!(observed.surface, InputSurface::NativeAccepted);
            let PasteLatch::Seen { native_identity } = frame.paste_latch else { panic!("seen required") };
            assert_eq!(observed.paste_latch, PasteLatch::Gone { native_identity });
            assert_eq!(observed.current_message, frame.message);
            assert_eq!(observed.current_attempt, frame.attempt);
        }
    }
}

#[test]
fn expanded_placeholder_or_quoted_arrow_cannot_hide_editable_rows() {
    for draft in [
        "Plan, search, build anything\n    retained draft",
        "Add a follow-up\n    retained draft",
        "Add a follow-up\n    Ask (shift+tab to cycle)",
        "\n    retained draft\n    → Add a follow-up",
    ] {
        let mut frame = frame(); frame.text = screen("", draft);
        assert_eq!(adapter().interpret(&frame).surface, InputSurface::ComposerContainsPaste);
        assert_unseen(&frame);
    }
    let mut frame = visible_frame(true);
    frame.text = frame.text.replace("controlled continuation", "→ Add a follow-up");
    let observed = adapter().interpret(&frame);
    assert!(matches!(observed.paste_latch, PasteLatch::Seen { .. }));
    assert_eq!(observed.surface, InputSurface::ComposerContainsPaste);
}

#[test]
fn expanded_input_requires_current_empty_baseline_and_owned_footer() {
    let original = visible_frame(true);
    let mut cases = Vec::new();
    let mut changed = original.clone(); changed.after_step = None; cases.push(changed);
    let mut changed = original.clone(); changed.baseline = None; cases.push(changed);
    let mut changed = original.clone(); changed.scope.session = None; cases.push(changed);
    let mut changed = original.clone(); changed.profile_id = "unknown".into(); cases.push(changed);
    let mut changed = original.clone(); changed.baseline.as_mut().unwrap().scope.pane = "%9".into(); cases.push(changed);
    let mut changed = original.clone(); changed.baseline.as_mut().unwrap().scope.sequence = 2; cases.push(changed);
    let mut changed = original.clone(); changed.baseline.as_mut().unwrap().text = screen("", "retained draft"); cases.push(changed);
    let mut changed = original.clone(); changed.baseline.as_mut().unwrap().text = screen(&token(&changed), "Add a follow-up"); cases.push(changed);
    let mut changed = original.clone(); changed.text = changed.text.replace("/owned/cwd", "/different/cwd"); cases.push(changed);
    let mut changed = original.clone(); changed.text = changed.text.replace("Run Everything", "unknown footer"); cases.push(changed);
    let mut changed = original.clone(); changed.text = changed.text.replace("/owned/cwd\n", ""); cases.push(changed);
    let mut changed = original.clone(); changed.text = screen("⠘⠣ Working", &format!("\n    {}", token(&changed))); cases.push(changed);
    let mut changed = original.clone(); changed.text = changed.text.replace(&token(&changed), &format!("{}\n    {}", token(&changed), token(&changed))); cases.push(changed);
    let mut changed = original; changed.text = screen(&token(&changed), "Add a follow-up"); cases.push(changed);
    for frame in cases { assert_unseen(&frame); }
}

#[test]
fn expanded_acceptance_does_not_follow_disappearance_busy_answers_or_dirty_composer() {
    let mut frame = visible_seen_frame();
    frame.after_step = Some(StepKind::InitialSubmit);
    for history in ["", "⠘⠣ Working", "5535", "team report_result"] {
        frame.text = screen(history, "Add a follow-up");
        assert_latched_unaccepted(&frame);
    }
    for draft in [
        "retained draft", "Add a follow-up\n    retained draft", "\n    retained draft",
    ] {
        frame.text = screen(&token(&frame), draft);
        assert_latched_unaccepted(&frame);
    }
    frame.text = screen(&format!("{}\n{}", token(&frame), token(&frame)), "Add a follow-up");
    assert_latched_unaccepted(&frame);
    frame.text = screen(&token(&frame), "Add a follow-up").replace("/owned/cwd", "/different/cwd");
    assert_latched_unaccepted(&frame);
}

#[test]
fn footer_and_old_transcript_tokens_never_authorize_an_expanded_paste() {
    let mut frame = visible_frame(true);
    frame.text = screen("", "\n    unrelated draft").replace("/owned/cwd", &format!("/owned/cwd/{}", token(&frame)));
    assert_unseen(&frame);
    frame.text = screen("", "\n    unrelated draft").replace("Extra High  Run", &format!("Extra High {}  Run", token(&frame)));
    assert_unseen(&frame);
    frame.text = screen(&token(&frame), "\n    unrelated draft");
    assert_unseen(&frame);
    // Resumed history may scroll the banner away: the current composer token is
    // judged by the composer/footer grammar exactly as it is with the banner.
    let with_banner = screen("", &format!("\n    {}", token(&frame)));
    frame.text = with_banner.clone();
    let expected = adapter().interpret(&frame).paste_latch;
    frame.text = with_banner.replace("Cursor Agent\nv2026.10.01-e373342\n", "");
    assert_eq!(adapter().interpret(&frame).paste_latch, expected);
}

#[test]
fn expanded_region_uses_native_mode_chrome_but_never_an_old_footer() {
    let mut frame = visible_frame(false);
    frame.text = frame.text.replace("\nGPT-5.6", "\n  Ask (shift+tab to cycle)\nGPT-5.6");
    assert!(matches!(adapter().interpret(&frame).paste_latch, PasteLatch::Seen { .. }));
    let ready = screen("", "Add a follow-up").replace("\nGPT-5.6", "\n  Ask (shift+tab to cycle)\nGPT-5.6");
    frame.text = ready.clone();
    assert_eq!(adapter().interpret(&frame).surface, InputSurface::ComposerReady);
    for current in [
        screen("", "Add a follow-up").replace("Run Everything", "unknown footer"),
        screen("", &format!("\n    {}", token(&frame))).replace("Run Everything", "unknown footer"),
    ] {
        frame.text = format!("{ready}{current}");
        assert_eq!(adapter().interpret(&frame).surface, InputSurface::ShellOrUnknown);
        assert_unseen(&frame);
    }
}
