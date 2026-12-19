//! PERF-6 (shutdown process-table budget) + swallow-family batch 1 (shutdown probe
//! observability) contracts.
//!
//! Basis docs (sole inputs):
//! - `.team/artifacts/perf6-shutdown-deadline-locate.md` (architect; budget table:
//!   today a happy-path shutdown forks `ps` 10-15x and sleeps R×(0.15..1.15)s serially)
//! - `.team/artifacts/perf6-cr-verdict.md` (constitution-reviewer; C-①-1..5 single
//!   snapshot, C-②-1..8 batched signals; N39 same-snapshot derivation)
//! - `.team/artifacts/swallow-family-slices.md` batch 1 (shutdown/process probes must
//!   not swallow failures: probe_failed events + degraded markers, CLAUDE.md §5)
//!
//! Real-machine grounding: the 20s ShutdownDeadline false-timeout was measured live on
//! this machine (lane-a0, load 5-7: every phase hits {"status":"timeout"}); Python
//! 0.2.11 shutdown performs ZERO ps scans (runtime.py:485-560) — the scan machinery is
//! an RS addition whose cost must be bounded by itself.
//!
//! Shape: PATH-shim `ps` counting (forks recorded to a file, then exec /bin/ps) — the
//! contract counts forks, never wall-time under load. Reaped processes are test-owned
//! `sleep`/`sh` children. No live coordinator, no real workspace is touched.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "support/hermetic.rs"]
mod hermetic;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

#[cfg(unix)]
#[path = "support/proc_guard.rs"]
mod proc_guard;
#[cfg(unix)]
use proc_guard::FixtureGroup;

use serde_json::json;
use serial_test::serial;
use team_agent::cli::lifecycle_port;
use team_agent::state::persist::save_runtime_state;

/// C-①-5 (reverse case `shutdown_full_run_ps_fork_count_le_4`): one bare shutdown must
/// fork `ps` at most K=4 times (entry snapshot 1 + residual verification 1 +
/// coordinator discover 1 + 1 headroom). Today the same table is re-fetched by
/// protection / pgids / per-root tree walks / residual rounds: 10-15 forks.
#[test]
#[cfg(unix)]
#[serial(perf6)]
fn perf6_shutdown_ps_fork_budget_le_4() {
    let _env = hermetic::HermeticTestEnv::enter("perf6-shutdown");
    let ws = tmp_ws("ps-budget");
    let _children = seed_reapable_state(&ws);
    let count_file = ws.join("ps-count.log");
    let _path_guard = install_counting_ps_shim(&ws, &count_file);

    lifecycle_port::shutdown(&ws, false, None).expect("bare shutdown should succeed");

    let forks = std::fs::read_to_string(&count_file)
        .unwrap_or_default()
        .lines()
        .count();
    assert!(
        forks <= 4,
        "C-①-5: a full shutdown must fork ps <= 4 times (single entry snapshot + one \
residual-verification re-fetch + coordinator discover + headroom); got {forks} forks. \
Python 0.2.11 shutdown forks ZERO ps; the RS scan machinery must bound its own cost."
    );
    drop(_path_guard);
    assert_shutdown_signals(&ws, &_children.iter().map(|child| child.id()).collect::<Vec<_>>());
}

/// Leader's loose regression bound (verdict `wallclock_low_load_under_5s`): on an idle
/// machine the whole shutdown must finish in <5s — this guards the serial per-root
/// sleep chain (R×(0.15..1.15)s lower bound), not load timing.
#[test]
#[cfg(unix)]
#[serial(perf6)]
fn perf6_shutdown_wallclock_low_load_under_5s() {
    let _env = hermetic::HermeticTestEnv::enter("perf6-shutdown");
    let ws = tmp_ws("wallclock");
    let _children = seed_reapable_state(&ws);

    let start = std::time::Instant::now();
    lifecycle_port::shutdown(&ws, false, None).expect("bare shutdown should succeed");
    let elapsed = start.elapsed();

    assert!(
        elapsed < std::time::Duration::from_secs(5),
        "wallclock regression bound (idle machine): shutdown took {elapsed:?}; the \
batched TERM->grace->KILL rework must remove the serial per-root sleep chain \
(C-②: union TERM -> shared >=150ms grace -> union KILL -> single wait)"
    );
    assert_shutdown_signals(&ws, &_children.iter().map(|child| child.id()).collect::<Vec<_>>());
}

// P3-lite C30 (2026-12-05): the two source-text cases are retired. TERM -> grace -> KILL
// order is pinned behaviourally by the grace-window and mixed fast/slow cases below; the
// single-snapshot grep was vacuous (its markers no longer exist in the source).

/// C-②-6 (GREEN lock `slow_cleanup_process_survives_grace_window`): a process that
/// exits gracefully ~100ms after SIGTERM must finish inside the >=150ms grace window
/// and never be SIGKILLed. Observable: the TERM handler writes a marker file before
/// exiting — a SIGKILL inside the grace window would preempt the write. (The process
/// is double-hop detached: in-process shutdown waitpid()s its victims, so a direct
/// child's exit status is consumed before the test could read it.)
#[test]
#[cfg(unix)]
#[serial(perf6)]
fn perf6_grace_window_slow_cleanup_not_killed() {
    let _env = hermetic::HermeticTestEnv::enter("perf6-shutdown");
    let ws = tmp_ws("grace");
    let marker = ws.join("graceful-exit.marker");
    let (pid, _guard) = spawn_detached_trap_loop(
        &ws,
        &format!(
            "sleep 0.1; echo graceful > {}; exit 0",
            marker.to_string_lossy()
        ),
    );
    seed_state_with_pids(&ws, &[pid]);

    lifecycle_port::shutdown(&ws, false, None).expect("bare shutdown should succeed");

    assert!(
        wait_until(3_000, || marker.exists()),
        "C-②-6: the TERM handler (100ms graceful exit) must complete inside the \
>=150ms grace window without being preempted by SIGKILL; marker file missing"
    );
    assert_shutdown_signals(&ws, &[pid]);
}

/// C-②-8 (GREEN lock `mixed_fast_slow_pid_get_correct_kill`): a fast-exiting pid and
/// a TERM-ignoring pid in the same shutdown — the stubborn one must be escalated to
/// SIGKILL and be gone; the fast one exits on TERM (marker written).
#[test]
#[cfg(unix)]
#[serial(perf6)]
fn perf6_mixed_fast_slow_kill_semantics() {
    let _env = hermetic::HermeticTestEnv::enter("perf6-shutdown");
    let ws = tmp_ws("mixed");
    let fast_marker = ws.join("fast-exit.marker");
    let (fast, _fast_guard) = spawn_detached_trap_loop(
        &ws,
        &format!(
            "echo fast > {}; exit 0",
            fast_marker.to_string_lossy()
        ),
    );
    let (stubborn, _stubborn_guard) = spawn_detached_trap_loop(&ws, "");
    seed_state_with_pids(&ws, &[fast, stubborn]);

    lifecycle_port::shutdown(&ws, false, None).expect("bare shutdown should succeed");

    let mut failures = Vec::new();
    if !wait_until(3_000, || fast_marker.exists()) {
        failures.push(
            "C-②-8: the fast pid must exit via its TERM handler (marker missing)".to_string(),
        );
    }
    if !wait_until(3_000, || !pid_alive(stubborn)) {
        let status = std::process::Command::new("ps")
            .args(["-p", &stubborn.to_string(), "-o", "pid=,ppid=,etime=,stat=,comm="])
            .output()
            .expect("inspect stubborn fixture process");
        failures.push(format!(
            "C-②-8: the TERM-ignoring pid {stubborn} must be escalated to SIGKILL and be gone; ps={}",
            String::from_utf8_lossy(&status.stdout)
        ));
    }
    assert!(
        failures.is_empty(),
        "C-②-8 mixed kill semantics failed:\n{}",
        failures.join("\n")
    );
    assert_shutdown_signals(&ws, &[fast, stubborn]);
}

/// Swallow batch 1 family contract: when the `ps` probe itself FAILS, shutdown must
/// not silently pretend "no processes" — the failure must be observable (a
/// `*probe_failed*` event with a non-null error) and the result must carry a degraded
/// marker instead of a clean fake-green (CLAUDE.md §5: any "looks executed but had no
/// effect" needs a log that explains why).
#[test]
#[cfg(unix)]
#[serial(perf6)]
fn swallow1_broken_ps_probe_is_observable_not_silent() {
    let ws = tmp_ws("broken-ps");
    let _children = seed_reapable_state(&ws);
    let _path_guard = install_failing_ps_shim(&ws);

    let result = lifecycle_port::shutdown(&ws, false, None)
        .expect("shutdown should still complete in degraded mode");

    let events = std::fs::read_to_string(ws.join(".team/logs/events.jsonl")).unwrap_or_default();
    let mut failures = Vec::new();
    let probe_event = events.lines().find(|line| line.contains("probe_failed"));
    match probe_event {
        None => failures.push(
            "batch1: ps failure produced NO probe_failed event — the empty process table \
silently masquerades as 'no processes' (cli/mod.rs:738-740 `_ => return Vec::new()`)"
                .to_string(),
        ),
        Some(line) => {
            if line.contains("\"error\":null") || line.contains("\"error\": null") {
                failures.push(format!(
                    "batch1: probe_failed event must carry a non-null error field; line={line}"
                ));
            }
        }
    }
    let result_text = result.to_string();
    if !result_text.contains("degraded") {
        failures.push(format!(
            "batch1: the shutdown result must carry a probe_degraded marker instead of a \
clean fake-green; result={result_text}"
        ));
    }
    assert!(
        failures.is_empty(),
        "swallow batch1 probe-observability contract failed:\n{}",
        failures.join("\n")
    );
}

// ───────────────────────────────────── fixtures ─────────────────────────────────────

/// State with two bounded, pipe-bound test-owned children registered as pane pids.
#[cfg(unix)]
fn seed_reapable_state(ws: &Path) -> Vec<FixtureGroup> {
    // c8639440: birth identity and real argv ownership must both authorize the measured kills.
    let children: Vec<_> = (0..2).map(|_| {
        let mut command = std::process::Command::new("/bin/sh");
        command.args(["-c", "read _; exit 0", "fixture-worker", "--workspace"])
            .arg(ws).current_dir(ws);
        FixtureGroup::spawn(&mut command, ws, std::time::Duration::from_secs(30))
    }).collect();
    seed_state_with_pids(ws, &[children[0].id(), children[1].id()]);
    children
}

#[cfg(unix)]
fn assert_shutdown_signals(ws: &Path, pids: &[u32]) {
    let log = std::fs::read_to_string(ws.join(".team/logs/events.jsonl")).unwrap();
    let signals = log.lines().map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .filter(|event| event["event"] == "transport.pre_kill_audit" && event["action"] == "signal-pid")
        .collect::<Vec<_>>();
    for pid in pids {
        assert!(signals.iter().any(|event| event["targets"].as_array()
            .is_some_and(|targets| targets.contains(&json!(pid.to_string())))),
            "owned PID {pid} was not a shutdown signal target: {signals:?}");
        assert!(!pid_alive(*pid), "owned PID {pid} survived before the fixture guard dropped");
    }
    eprintln!("PERF6 signal audit for {pids:?}: {signals:?}");
}

#[cfg(unix)]
fn seed_state_with_pids(ws: &Path, pids: &[u32]) {
    let mut agents = serde_json::Map::new();
    for (index, pid) in pids.iter().enumerate() {
        let id = format!("w{index}");
        let rollout = ws.join(format!("rollout-{id}.jsonl"));
        std::fs::write(&rollout, "{\"method\":\"turn/started\",\"params\":{}}\n").unwrap();
        agents.insert(
            id.clone(),
            json!({
                "status": "running",
                "provider": "codex",
                "agent_id": id,
                "window": id,
                "pane_pid": pid,
                // c8639440: only the recorded birth identity authorizes signalling this carrier.
                "pane_birth_identity": team_agent_contract::host::process::process_birth_identity(*pid).unwrap(),
                "spawn_cwd": ws.to_string_lossy(),
                // A captured session keeps shutdown's refresh_provider_sessions from
                // scanning the provider home (the unbounded P2 read would eat the
                // whole 20s deadline before the phases under test even start).
                "session_id": format!("44444444-5555-4666-8777-88888888888{index}"),
                "rollout_path": rollout.to_string_lossy(),
                "captured_via": "fs_watch",
                "attribution_confidence": "high",
            }),
        );
    }
    save_runtime_state(
        ws,
        &json!({
            "session_name": "team-perf6",
            "active_team_key": "team-perf6",
            "agents": agents,
        }),
    )
    .unwrap();
}

struct PathGuard {
    old_path: String,
}

impl Drop for PathGuard {
    fn drop(&mut self) {
        std::env::set_var("PATH", &self.old_path);
        std::env::remove_var("PS_COUNT_FILE");
    }
}

fn install_shim(ws: &Path, script: &str) -> PathGuard {
    let shim_dir = ws.join("shim-bin");
    std::fs::create_dir_all(&shim_dir).unwrap();
    std::fs::write(shim_dir.join("ps"), script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(shim_dir.join("ps"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
    }
    let old_path = std::env::var("PATH").unwrap_or_default();
    std::env::set_var(
        "PATH",
        format!("{}:{}", shim_dir.to_string_lossy(), old_path),
    );
    PathGuard { old_path }
}

/// `ps` shim that records each fork and then behaves like the real ps.
fn install_counting_ps_shim(ws: &Path, count_file: &Path) -> PathGuard {
    std::env::set_var("PS_COUNT_FILE", count_file);
    install_shim(
        ws,
        "#!/bin/sh\necho fork >> \"$PS_COUNT_FILE\"\nexec /bin/ps \"$@\"\n",
    )
}

/// `ps` shim that always fails (probe outage injection).
fn install_failing_ps_shim(ws: &Path) -> PathGuard {
    install_shim(
        ws,
        "#!/bin/sh\necho 'ps: injected probe failure' >&2\nexit 1\n",
    )
}

/// Owned double-hop detach: the loop is not a child of the test process.
/// Assert SUT cleanup before the returned guard drops, including on failure.
#[cfg(unix)]
fn spawn_detached_trap_loop(ws: &Path, term_handler: &str) -> (u32, FixtureGroup) {
    let ready = ws.join("loop-ready");
    let _ = std::fs::remove_file(&ready);
    let (guard, pid) = FixtureGroup::detached(
        ws,
        r#"trap "$1" TERM; : > "$4"; sleep 60 & wait $!"#,
        &[term_handler.into(), "--workspace".into(), ws.as_os_str().to_owned(), ready.as_os_str().to_owned()],
        std::time::Duration::from_secs(60),
    );
    assert!(wait_until(3_000, || ready.exists()), "fixture trap not ready");
    (pid, guard)
}

fn pid_alive(pid: u32) -> bool {
    let output = std::process::Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "stat="])
        .output()
        .expect("inspect detached fixture process state");
    String::from_utf8_lossy(&output.stdout)
        .trim()
        .chars()
        .next()
        .is_some_and(|state| state != 'Z')
}

fn wait_until(timeout_ms: u64, mut check: impl FnMut() -> bool) -> bool {
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);
    loop {
        if check() {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

fn tmp_ws(tag: &str) -> PathBuf {
    static N: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "ta-rs-perf6-{tag}-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::canonicalize(dir).unwrap()
}
