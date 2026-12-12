//! Live truncation notices share the message's byte and escaping limits.
use team_agent::station::send::render;

#[test]
fn truncation_notice_with_a_large_message_id_fits_the_live_budget() {
    let body = "a".repeat(65_537);
    let id = "🍏".repeat(16_384);
    let live = render("operator", &body, &id, false);
    assert!(live.len() <= 65_536, "{} bytes", live.len());
    assert!(live.contains("inbox"));
}

#[test]
fn truncation_notice_cannot_reintroduce_raw_escape_bytes() {
    let body = "a".repeat(65_537);
    let live = render("operator", &body, "id-\x1b[34mblue\x1b[0m", false);
    assert!(live.contains("inbox"));
    assert!(!live.contains('\x1b'), "raw ESC in live truncation notice");
}
