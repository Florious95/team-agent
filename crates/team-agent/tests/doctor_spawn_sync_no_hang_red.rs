//! Installer doctor self-check must be bounded under Node spawnSync stdout capture.
//!
//! User-visible failure: `npx @team-agent/installer install` prints the install lines and then never
//! exits. The installer runs `team-agent doctor --json` with Node `spawnSync`, so it waits for the
//! doctor process to exit and for the captured stdout pipe to close.
//!
//! This command-level contract keeps the reproducer local and subscription-free: a clean cwd contains
//! a FIFO, and `doctor --json` must not recursively open arbitrary workspace files in a way that can
//! block the installer.

#![allow(clippy::expect_used, clippy::panic)]

#[path = "support/hermetic.rs"]
mod hermetic_guard;
#[allow(dead_code)]
fn _hermetic_boundary_marker(_: &hermetic_guard::HermeticTestEnv) {}

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_team-agent")
}

fn tmp_cwd(tag: &str) -> PathBuf {
    static CTR: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "ta-doctor-spawnsync-red-{tag}-{}-{}",
        std::process::id(),
        CTR.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp cwd");
    std::fs::canonicalize(dir).expect("canonical temp cwd")
}

#[test]
fn doctor_json_spawn_sync_self_check_does_not_hang_on_clean_cwd_with_fifo() {
    let cwd = tmp_cwd("fifo");
    let home = tmp_cwd("home");
    let fifo = cwd.join("installer-doctor-must-not-block-on-this-fifo");
    make_fifo(&fifo);

    // The budget is the installer's own doctor budget (npm/install.mjs DOCTOR_TIMEOUT_MS =
    // 5000): a hang still times out, while CPU load on a shared runner no longer trips a
    // tighter proxy (900 ms timed out at Base under load, P3L-F5).
    let script = format!(
        r#"
const {{ spawnSync }} = require('node:child_process');
const result = spawnSync({bin:?}, ['doctor', '--json'], {{
  cwd: {cwd:?},
  env: {{
    PATH: {path:?},
    HOME: {home:?},
    TMPDIR: {tmp:?},
    LANG: 'C'
  }},
  encoding: 'utf8',
  timeout: 5000
}});
process.stdout.write(JSON.stringify({{
  status: result.status,
  signal: result.signal,
  error: result.error ? String(result.error) : null,
  stdout_len: (result.stdout || '').length,
  stderr: (result.stderr || '').slice(0, 200)
}}));
"#,
        bin = bin(),
        path = std::env::var("PATH").unwrap_or_default(),
        cwd = cwd.to_string_lossy(),
        home = home.to_string_lossy(),
        tmp = std::env::temp_dir().to_string_lossy(),
    );

    let output = Command::new("node")
        .arg("-e")
        .arg(script)
        .output()
        .expect("run node spawnSync reproducer");
    assert!(
        output.status.success(),
        "node reproducer itself must run; stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report = String::from_utf8_lossy(&output.stdout);

    assert!(
        !report.contains("ETIMEDOUT"),
        "installer self-check contract: `team-agent doctor --json` must not hang under Node \
         spawnSync stdout capture in a clean cwd. Current doctor recursively scans cwd and blocks \
         opening FIFO-like files, so install.mjs can wait forever. spawnSync report: {report}"
    );
    // 🔴 2026-08-23 RETIRED: `report.contains(r#""status":0"#) && ..."stdout_len":"` —
    // "doctor should exit 0 and emit JSON for installer to parse".
    // It assumed the installer needs a PROVIDER-AVAILABILITY REPORT to parse.
    // 落盘需求 (`.team/artifacts/test-asset-liabilities.md:101-102`, 用户原话):
    // 装机 = 更新 provider 位置 + skill 位置 + 装 CLI，**不需要告诉他缺什么** —— and it
    // names this very assertion as 多余需求. ⇒ deleted, not weakened.
    // ⚠️ 仍然保留的是上面那条「不得挂死」: it is anchored by the SAME requirement's
    // third item ——「装好 CLI」—— because a doctor that never returns makes
    // `npx @team-agent/installer install` never finish.
}

fn make_fifo(path: &Path) {
    let output = Command::new("mkfifo")
        .arg(path)
        .output()
        .expect("run mkfifo");
    assert!(
        output.status.success(),
        "mkfifo failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
