//! 0.3.3 pre-ship contracts through the public `team-agent` binary.
//!
//! What remains: the retired `collect` ingestion verb is refused as an unknown
//! command (exit 1), writes no runtime state and leaves the result file untouched.
//! The tit16 real-machine case (live coordinator process and `coordinator` verb,
//! both retired) was retired in P3-lite B1 (2026-12-05).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, dead_code)]

#[path = "support/hermetic.rs"]
mod hermetic_guard;
#[allow(dead_code)]
fn _hermetic_boundary_marker(_: &hermetic_guard::HermeticTestEnv) {}

use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_team-agent")
}

#[test]
fn collect_explicit_invalid_result_file_remains_fatal() {
    static N: AtomicU64 = AtomicU64::new(0);
    let root = std::env::temp_dir().join(format!(
        "ta-rs-collect-{}-{}-{}",
        std::process::id(),
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(root.join("home")).unwrap();
    let bad = root.join("bad-result.json");
    let bad_bytes = r#"{"schema_version":"result_envelope_v1","task_id":"manual","agent_id":"worker_a"}"#;
    std::fs::write(&bad, bad_bytes).unwrap();
    let output = Command::new(bin())
        .env_clear()
        .env("HOME", root.join("home"))
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .current_dir(&root)
        .args(["collect", "--workspace"])
        .arg(&root)
        .arg("--result-file")
        .arg(&bad)
        .arg("--json")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(
        output.status.code(),
        Some(1),
        "explicit --result-file ingestion must remain fatal (exit 1); stdout={stdout} stderr={stderr}"
    );
    assert!(
        stderr.contains("Unknown command: 'collect'"),
        "the retired ingestion verb must be refused as an unknown command, not run; stdout={stdout} stderr={stderr}"
    );
    assert!(!root.join(".team").exists(), "a refused ingestion must write no runtime state");
    assert_eq!(std::fs::read_to_string(&bad).unwrap(), bad_bytes, "the result file must be untouched");
    let _ = std::fs::remove_dir_all(&root);
}
