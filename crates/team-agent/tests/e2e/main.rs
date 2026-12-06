//! `tests/e2e/` — Team Agent CLI black-box E2E test framework.
//!
//! This is the SINGLE integration test binary (declared in
//! `crates/team-agent/Cargo.toml` as `[[test]] name="e2e"`). Every E2E test
//! goes through the `team-agent` CLI binary (built by `cargo test`), parses
//! JSON output, and asserts on observable side effects (state.json,
//! events.jsonl, tmux sessions, etc.). NO test calls `team_agent::*` library
//! APIs directly — that's what the other 80+ `*_red.rs` integration tests do.
//!
//! Run a single test:
//!
//! ```text
//! cargo test --package team-agent --test e2e -- test_quick_start_and_shutdown
//! ```
//!
//! Run all E2E tests serially (the workspace is per-test, so parallel is fine
//! by default; pass `--test-threads=1` only when debugging):
//!
//! ```text
//! cargo test --package team-agent --test e2e
//! ```
//!
//! Keep workspaces on disk after a failed run for forensics:
//!
//! ```text
//! TEAM_AGENT_KEEP_TEST_TMP=1 cargo test --package team-agent --test e2e
//! ```

#![allow(clippy::unwrap_used, clippy::expect_used)] // tests assert with unwrap/expect on purpose

// Preserve framework::* and the two existing qualified libtest names, but
// register the containment checks only in the canonical E2E target.
#[path = "."]
pub mod framework {
    #[path = "framework.rs"]
    mod fixture;
    pub use fixture::*;

    #[cfg(all(test, unix))]
    mod containment_tests {
        use super::fixture::containment_checks;

        #[test]
        #[serial_test::serial(env)]
        fn shutdown_fixture_replacement_waits_for_previous_server_death() {
            containment_checks::assert_shutdown_fixture_replacement();
        }

        #[test]
        #[serial_test::serial(env)]
        fn f14_owned_socket_registration_is_exact_and_drop_spares_unregistered_socket() {
            containment_checks::assert_owned_socket_registration_and_drop();
        }
    }
}
pub mod scripted_provider;
pub mod support;

mod cases {
    mod agent_001_start_agent_repair_missing_window;
    mod agent_002_stop_agent_single_worker;
    mod agent_003_reset_agent_discard_session;
    mod agent_004_add_agent_runtime;
    mod agent_005_remove_agent_runtime;
    mod agent_006_fork_agent;
    mod dirty_001_stale_pane_id;
    mod dirty_002_missing_tmux_socket;
    mod dirty_003_orphan_coordinator;
    mod dirty_004_stale_session_id_missing_backing;
    mod dirty_005_cross_team_binding_pollution;
    mod dirty_006_message_stuck_in_accepted;
    mod gate_hole_061_red;
    mod inbox_001_delivery_status_visible;
    mod lnch_001_quick_start_basic;
    mod lnch_002_duplicate_session;
    mod lnch_003_missing_profile;
    mod lnch_004_display_backend_none;
    mod rec_002_doctor_checks;
    mod rec_003_diagnose_output;
    mod rest_001_refuses_stale_session;
    mod rest_002_never_captured_auto_fresh;
    mod rest_012_mixed_resume_fresh;
    mod rest_013_allow_fresh_flag;
    mod rest_014_multi_team_selector;
    mod rfs_restart_false_success_contract;
    mod send_001_fake_worker;
    mod send_002_send_to_stopped;
    mod send_003_send_json_shape;
    mod send_007_send_broadcast;
    mod send_008_watch_result_missing_worker_window;
    mod send_009_worker_repair_requeues_blocked_message;
    mod shut_001_clean_shutdown;
    mod shut_002_false_green_guard;
    mod shut_003_idempotent;
    mod shut_004_cleans_coordinator;
    mod stat_001_status_json_shape;
    mod stat_002_status_stopped_team;
    mod stat_003_status_dirty_state_reporting;
    mod start_add_agent_help_flags_contract_red;
    mod wleak_worker_delivery_socket_leak_contract;
    mod reminder_and_single_worker_stop_contract_red;
}

// Keep framework self-tests in the canonical E2E target; the bypass target
// imports framework helpers only and must not compile these tests again.
#[cfg(test)]
mod framework_tests {
    use super::framework::*;
    use serde_json::json;

    #[test]
    fn owned_coordinator_predicate_requires_debug_binary_and_e2e_workspace() {
        let ws = TestWorkspace::new("cleanup-predicate");
        let bin = ta_binary();
        ws.record_ta_binary(&bin);
        let workspace = ws.path().to_string_lossy();

        let owned = format!("{} coordinator --workspace {workspace}", bin.display());
        assert!(
            ws.command_is_owned_coordinator(&owned),
            "debug binary plus exact e2e temp workspace should be owned"
        );

        let platform_tmp_ws = TestWorkspace {
            path: normalize_existing_path(&std::env::temp_dir())
                .join(format!("ta-e2e-platform-{}-0", std::process::id())),
            ta_binary: std::sync::Mutex::new(Some(normalize_existing_path(&bin))),
            owned_tmux_sockets: std::sync::Mutex::new(Vec::new()),
            fixture_lifetime: std::sync::Mutex::new(None),
            caller: None,
            tmux_root: Default::default(),
        };
        let platform_tmp_owned = format!(
            "{} coordinator --workspace {}",
            bin.display(),
            platform_tmp_ws.path().display()
        );
        assert!(
            platform_tmp_ws.command_is_owned_coordinator(&platform_tmp_owned),
            "debug binary plus exact platform temp e2e workspace should be owned"
        );

        let local =
            format!("/Users/runner/.local/bin/team-agent coordinator --workspace {workspace}");
        assert!(
            !ws.command_is_owned_coordinator(&local),
            "installed local binary must never be owned by the E2E cleanup"
        );

        let runtime = format!(
            "/Users/runner/.team-agent/runtime/0.4.8/bin/team-agent coordinator --workspace {workspace}"
        );
        assert!(
            !ws.command_is_owned_coordinator(&runtime),
            "runtime-installed binary must never be owned by the E2E cleanup"
        );

        let real_workspace = format!(
            "{} coordinator --workspace /Users/runner/Documents/code/team-agent-public",
            bin.display()
        );
        assert!(
            !ws.command_is_owned_coordinator(&real_workspace),
            "debug binary alone is not enough without the exact private e2e workspace"
        );
    }

    #[test]
    fn no_caller_worker_only_fixture_rejects_incomplete_facts() {
        let spawned = json!({
            "ok": false,
            "status": "leader_binding_incomplete",
            "reason": "caller_pane_missing",
            "session_name": "team-neg",
            "readiness": {"all_workers_spawned": true, "reason": "caller_pane_missing"}
        });
        let missing_spawned = json!({
            "ok": false,
            "status": "leader_binding_incomplete",
            "reason": "caller_pane_missing",
            "session_name": "team-neg",
            "readiness": {"all_workers_spawned": false, "reason": "caller_pane_missing"}
        });
        let wrong_status = json!({
            "ok": false,
            "status": "failed",
            "reason": "caller_pane_missing",
            "session_name": "team-neg",
            "readiness": {"all_workers_spawned": true, "reason": "caller_pane_missing"}
        });
        let bind_ok = json!({
            "ok": true,
            "status": "launched",
            "session_name": "team-neg",
            "readiness": {"all_workers_spawned": true}
        });
        fn wrap(value: serde_json::Value) -> TaResult {
            TaResult {
                argv: vec!["team-agent".into(), "quick-start".into()],
                stdout: value.to_string(),
                stderr: String::new(),
                exit_code: 1,
            }
        }
        assert!(no_caller_worker_only_fixture_started(&wrap(spawned.clone())));
        assert!(!no_caller_worker_only_fixture_started(&wrap(missing_spawned)));
        assert!(!no_caller_worker_only_fixture_started(&wrap(wrong_status)));
        assert!(!no_caller_worker_only_fixture_started(&wrap(bind_ok.clone())));
        assert!(quick_start_launched(&wrap(bind_ok)));
        assert!(!quick_start_launched(&wrap(spawned.clone())));
    }

    #[test]
    #[serial_test::serial(env)]
    fn positive_subprocess_callers_are_distinct_and_do_not_mutate_global_environment() {
        let keys = ["HOME", "TMUX", "TMUX_PANE", "TEAM_AGENT_LEADER_PROVIDER"];
        let before = keys.map(|key| std::env::var_os(key));
        let endpoints = {
            let one = TestWorkspace::new("caller-one").with_fake_spec(&["a"]);
            let two = TestWorkspace::new("caller-two").with_fake_spec(&["a"]);
            let configured = |ws: &TestWorkspace| {
                let mut command = std::process::Command::new(ta_binary());
                ws.caller.as_ref().unwrap().configure_command(&mut command);
                command.get_envs().filter_map(|(key, value)| {
                    value.map(|value| (key.to_string_lossy().into_owned(), value.to_string_lossy().into_owned()))
                }).collect::<std::collections::BTreeMap<_, _>>()
            };
            let one_env = configured(&one);
            let two_env = configured(&two);
            assert_ne!(one_env["TMUX"], two_env["TMUX"]);
            assert_ne!(one_env["HOME"], two_env["HOME"]);
            assert_eq!(one_env["TEAM_AGENT_LEADER_PROVIDER"], "fake");
            assert_eq!(two_env["TEAM_AGENT_LEADER_PROVIDER"], "fake");
            assert_eq!(keys.map(|key| std::env::var_os(key)), before);
            [one_env["TMUX"].split(',').next().unwrap().to_owned(),
             two_env["TMUX"].split(',').next().unwrap().to_owned()]
        };
        assert_eq!(keys.map(|key| std::env::var_os(key)), before);
        for endpoint in endpoints {
            assert!(!std::path::Path::new(&endpoint).exists(), "owned caller socket must be removed");
        }
    }

    #[test]
    fn drop_removes_workspace_and_exact_session_after_worker_is_stopped() {
        // R-M3: the coordinator is retired, so Drop has no daemon to stop; it must still remove the
        // workspace and clear exactly the owned session after the only worker was stopped.
        let team_id = format!("cleanup{}", std::process::id());
        let (workspace, tmux_socket, session_name) = {
            let ws = TestWorkspace::new("cleanup-drop").with_fake_spec(&["a"]);
            let qs = quick_start_fake(&ws, &team_id);
            assert!(quick_start_workers_available(&qs), "quick-start: {}", qs.stdout);
            let (tmux_socket, session_name) =
                ws.retain_owned_session_placeholder_window("drop-keep");

            let stop = run_ta(
                &ws,
                &[
                    "stop-agent",
                    "a",
                    "--workspace",
                    ws.path().to_str().unwrap(),
                    "--json",
                ],
            );
            assert!(
                stop.is_success(),
                "stop-agent exit {}; stdout={} stderr={}",
                stop.exit_code,
                stop.stdout,
                stop.stderr
            );
            assert!(
                read_pid(&ws.coordinator_pid_file()).is_none(),
                "no coordinator may be started by quick-start or stop-agent"
            );
            assert!(
                tmux_session_exists_on_socket(&tmux_socket, &session_name),
                "the owned session must survive stopping the only worker"
            );
            (ws.path().to_path_buf(), tmux_socket, session_name)
        };

        assert!(
            !workspace.exists(),
            "workspace {} should be removed by TestWorkspace::Drop",
            workspace.display()
        );
        assert!(
            !tmux_session_exists_on_socket(&tmux_socket, &session_name),
            "Drop must clear exact session {session_name} on {tmux_socket}"
        );
    }
}
