//! Broadcast returns one brief per worker; verify input in each live pane.
use crate::framework::*;

#[test]
fn send_007_broadcast_fanout_status() {
    let ws = TestWorkspace::new("send007").with_fake_spec(&["a", "b"]);
    let path = ws.path().to_str().unwrap();
    assert!(run_ta(&ws, &["start", "--workspace", path, "--json"]).is_success());
    let result = run_ta(
        &ws,
        &[
            "send",
            "--to",
            "a,b",
            "fanout-probe",
            "--workspace",
            path,
            "--json",
        ],
    );
    assert!(result.is_success(), "{} {}", result.stdout, result.stderr);
    let value = result.json();
    assert_eq!(value["ok"], true);
    assert!(value.get("messages").is_none());
    assert_eq!(value["sent"], 2);
    assert_eq!(value["stored"], 2);
    let receipts = value["results"].as_array().unwrap();
    assert_eq!(receipts.len(), 2);
    let mut recipients = receipts
        .iter()
        .map(|value| value["recipient"].as_str().unwrap())
        .collect::<Vec<_>>();
    recipients.sort_unstable();
    assert_eq!(recipients, ["a", "b"]);
    for receipt in receipts {
        assert_eq!(receipt.as_object().unwrap().len(), 4, "{receipt}");
        assert_eq!(receipt["status"], "sent");
        assert_eq!(receipt["ok"], true);
        assert_receipt_names_inbox_record(&ws, receipt);
        assert_recipient_input(&ws, receipt, "fanout-probe");
    }
    let _ = run_ta(
        &ws,
        &["stop", "--workspace", path, "--json"],
    );
}
