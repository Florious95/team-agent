use super::super::shutdown_ownership::{SessionOwnership, bare_shutdown_socket_cleanup, session_ownership};
use super::super::shutdown_run::shutdown_with_transport_and_state;
use super::super::shutdown_anchor::{extend_protection_with_leader_panes, observed_leader_anchor_pane_ids};
use std::path::{Path, PathBuf};
use serde_json::json;
use crate::lifecycle::reaper::ShutdownProtection;
use crate::platform::process_table::ProcessRow as ProcessInfo;

use std::collections::BTreeMap;

use crate::transport::test_support::OfflineTransport;
use crate::transport::{PaneId, PaneInfo, SessionName, Transport, WindowName};

fn ownership_pane(
    session: &SessionName,
    pane: &str,
    window: &str,
    cwd: Option<PathBuf>,
) -> PaneInfo {
    PaneInfo {
        pane_id: PaneId::new(pane),
        session: session.clone(),
        window_index: None,
        window_name: Some(WindowName::new(window)),
        pane_index: None,
        tty: None,
        current_command: None,
        current_path: cwd,
        active: false,
        pane_pid: None,
        leader_env: BTreeMap::new(),
    }
}

#[test]
fn leader_anchor_mixed_scopes_require_individual_lifetime_proof() {
    let socket = "/tmp/identity-a.sock";
    let mut pane = ownership_pane(&SessionName::new("team-research"), "%0", "researcher", None);
    pane.pane_pid = Some(4321);
    let mut state = json!({"session_name":"team-research", "tmux_socket":socket,
        "leader_receiver":{"pane_id":"%0", "tmux_socket":"/tmp/identity-b.sock"},
        "agents":{"researcher":{"pane_id":"%0", "pane_pid":4321,
            "spawned_at":"2026-10-31T00:00:00Z"}},
        "teams":{"current":{"leader_receiver":{"pane_id":"%0", "tmux_socket":socket,
            "attached_at":"2026-09-19T00:00:00Z"}}}});
    let panes = [pane];
    assert!(observed_leader_anchor_pane_ids(&state, Some(socket), &panes).is_empty());
    assert!(observed_leader_anchor_pane_ids(&state, Some("/tmp/identity-b.sock"), &[]).contains("%0"));
    // A child claim after this worker's spawn is a real protection,
    // even when another scope has a positively stale anchor at %0.
    state["leader_receiver"]["tmux_socket"] = json!(socket);
    state["teams"]["current"]["leader_receiver"]["attached_at"] = json!("2026-10-31T00:01:00Z");
    assert!(observed_leader_anchor_pane_ids(&state, Some(socket), &panes).contains("%0"));
    state["teams"]["current"]["leader_receiver"]["attached_at"] = json!("2026-09-19T00:00:00Z");
    state["teams"]["current"]["team_owner"] = json!({"pane_id":"%0", "tmux_socket":socket,
        "claimed_at":"2026-10-31T00:01:00Z"});
    assert!(observed_leader_anchor_pane_ids(&state, Some(socket), &panes).contains("%0"));
}

#[test]
fn leader_anchor_missing_time_requires_current_worker_without_nonce() {
    let socket = "/tmp/identity-a.sock";
    let mut pane = ownership_pane(&SessionName::new("team-research"), "%0", "researcher", None);
    pane.pane_pid = Some(4321);
    let mut state = json!({"session_name":"team-research", "tmux_socket":socket,
        "leader_receiver":{"pane_id":"%0", "tmux_socket":"/tmp/identity-b.sock"},
        "agents":{"researcher":{"pane_id":"%0", "pane_pid":4321}},
        "teams":{"current":{"session_name":null, "agents":{},
            "leader_receiver":{"pane_id":"%0", "tmux_socket":socket,
                "session_name":"old-leader-session"},
            "team_owner":{"pane_id":"%0", "epoch":1}}}});
    assert!(observed_leader_anchor_pane_ids(&state, Some(socket), std::slice::from_ref(&pane)).is_empty());
    assert!(observed_leader_anchor_pane_ids(&state, Some("/tmp/identity-b.sock"), std::slice::from_ref(&pane)).contains("%0"));
    state["teams"]["current"]["leader_receiver"]["binding_nonce"] = json!("child-binding");
    assert!(observed_leader_anchor_pane_ids(&state, Some(socket), std::slice::from_ref(&pane)).contains("%0"));
    state["teams"]["current"]["leader_receiver"].as_object_mut().unwrap().remove("binding_nonce");
    for pid in [None, Some(4322)] {
        pane.pane_pid = pid;
        assert!(observed_leader_anchor_pane_ids(&state, Some(socket), std::slice::from_ref(&pane)).contains("%0"));
    }
    pane.pane_pid = Some(4321);
    pane.session = SessionName::new("other-team");
    assert!(observed_leader_anchor_pane_ids(&state, Some(socket), std::slice::from_ref(&pane)).contains("%0"));
    pane.session = SessionName::new("team-research");
    pane.window_name = Some(WindowName::new("other-worker"));
    assert!(observed_leader_anchor_pane_ids(&state, Some(socket), std::slice::from_ref(&pane)).contains("%0"));
}

#[test]
fn leader_anchor_cross_scope_uncertain_records_remain_protected() {
    let socket = "/tmp/identity-a.sock";
    let mut pane = ownership_pane(&SessionName::new("team-research"), "%0", "researcher", None);
    pane.pane_pid = Some(4321);
    for (bound_at, spawned_at, nonce) in [
        (json!(null), json!("2026-10-31T00:00:00Z"), json!("child-binding")),
        (json!("invalid"), json!("2026-10-31T00:00:00Z"), json!(null)),
        (json!("2026-09-19T00:00:00Z"), json!(null), json!(null)),
        (json!("2026-10-31T00:00:00Z"), json!("2026-10-31T00:00:00Z"), json!(null)),
    ] {
        let state = json!({"session_name":"team-research", "tmux_socket":socket,
            "agents":{"researcher":{"pane_id":"%0", "pane_pid":4321, "spawned_at":spawned_at}},
            "teams":{"child":{"leader_receiver":{"pane_id":"%0", "tmux_socket":socket,
                "attached_at":bound_at, "binding_nonce":nonce}}}});
        assert!(observed_leader_anchor_pane_ids(&state, Some(socket), std::slice::from_ref(&pane)).contains("%0"));
    }
}

#[test]
fn dead_anchor_ownership_requires_native_dead_proof_and_all_owner_markers() {
    let workspace = std::env::temp_dir().canonicalize().unwrap();
    let session = SessionName::new("owned");
    let state = json!({"team_key": "owned", "generation": "g"});
    for (window, cwd, dead, team, generation, expected) in [
        (
            crate::tmux_backend::KEEPALIVE_WINDOW_NAME,
            None,
            Some(true),
            "owned",
            "g",
            SessionOwnership::Owned,
        ),
        (
            crate::tmux_backend::KEEPALIVE_WINDOW_NAME,
            None,
            Some(false),
            "owned",
            "g",
            SessionOwnership::Unknown,
        ),
        (
            crate::tmux_backend::KEEPALIVE_WINDOW_NAME,
            None,
            None,
            "owned",
            "g",
            SessionOwnership::Unknown,
        ),
        (
            "foreign",
            None,
            Some(true),
            "owned",
            "g",
            SessionOwnership::Unknown,
        ),
        (
            crate::tmux_backend::KEEPALIVE_WINDOW_NAME,
            Some(PathBuf::from("/foreign-workspace")),
            Some(true),
            "owned",
            "g",
            SessionOwnership::Unknown,
        ),
        (
            crate::tmux_backend::KEEPALIVE_WINDOW_NAME,
            None,
            Some(true),
            "other-team",
            "g",
            SessionOwnership::Foreign,
        ),
        (
            crate::tmux_backend::KEEPALIVE_WINDOW_NAME,
            None,
            Some(true),
            "owned",
            "other-generation",
            SessionOwnership::Foreign,
        ),
    ] {
        let mut transport =
            OfflineTransport::new().with_session_owner(&workspace, team, generation);
        if let Some(dead) = dead {
            transport = transport.with_pane_dead("%1", dead);
        }
        let targets = vec![
            ownership_pane(&session, "%2", "assistant", Some(workspace.clone())),
            ownership_pane(&session, "%1", window, cwd),
        ];
        assert_eq!(
            session_ownership(&workspace, &state, &transport, &session, &targets),
            expected
        );
        if expected == SessionOwnership::Foreign {
            assert!(
                !transport.calls().contains(&"pane_is_dead"),
                "owner gates must precede exemption"
            );
        }
        assert!(!transport.calls().contains(&"kill_session"));
    }
}

#[test]
#[cfg(unix)]
#[ignore = "isolated native tmux: explicit Grok execution, no provider subscription"]
fn dead_anchor_scoped_shutdown_reaps_worker_wrapper_and_spares_other_team() {
    let root = std::env::temp_dir().join(format!(
        "ta-r2-{}-{}",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap(),
    ));
    std::fs::create_dir(&root).unwrap();
    let root = root.canonicalize().unwrap();
    let workspace = root.join("owned");
    let foreign_workspace = root.join("foreign");
    std::fs::create_dir(&workspace).unwrap();
    std::fs::create_dir(&foreign_workspace).unwrap();
    let endpoint = root.join("sock");
    let transport = crate::tmux_backend::TmuxBackend::with_runner_for_tmux_endpoint(
        Box::new(crate::tmux_backend::RealCommandRunner),
        endpoint.to_str().unwrap(),
    );
    let session = SessionName::new("round2-owned");
    let foreign = SessionName::new("round2-foreign");
    struct Cleanup<'a>(
        &'a crate::tmux_backend::TmuxBackend,
        [&'a SessionName; 2],
        &'a Path,
    );
    impl Drop for Cleanup<'_> {
        fn drop(&mut self) {
            for session in self.1 {
                let _ = self.0.kill_session(session);
            }
            let _ = std::fs::remove_dir_all(self.2);
        }
    }
    let _cleanup = Cleanup(&transport, [&session, &foreign], &root);
    let env = BTreeMap::new();
    let argv = vec!["sh".to_string(), "-c".to_string(), "exit 0".to_string()];
    let first = transport
        .spawn_first_with_worker_shell_wrapper(
            &session,
            &WindowName::new("assistant"),
            &argv,
            &workspace,
            &env,
            &[],
            "pi",
        )
        .unwrap();
    transport
        .set_session_owner_with_generation(&session, &workspace, "round2-owned", "g")
        .unwrap();
    transport
        .preserve_session_before_stop(
            &session,
            &[crate::transport::Target::Pane(first.pane_id.clone())],
        )
        .unwrap();
    transport.kill_pane(&first.pane_id).unwrap();
    let worker = transport
        .spawn_into_with_worker_shell_wrapper(
            &session,
            &WindowName::new("assistant"),
            &argv,
            &workspace,
            &env,
            &[],
            "pi",
        )
        .unwrap();
    let foreign_worker = transport
        .spawn_first(
            &foreign,
            &WindowName::new("other"),
            &["sleep".to_string(), "60".to_string()],
            &foreign_workspace,
            &env,
        )
        .unwrap();
    transport
        .set_session_owner_with_generation(
            &foreign,
            &foreign_workspace,
            "round2-foreign",
            "foreign-g",
        )
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    let marker = format!(
        "{} 0",
        crate::tmux_backend::worker_provider_exit_marker("pi")
    );
    loop {
        // This controlled fixture prints nothing: the worker wrapper
        // and its inert tail supply these two lines. provider_exit_status
        // is a leader-only receipt, not a worker-wrapper observation.
        let captured = transport
            .capture(
                &crate::transport::Target::Pane(worker.pane_id.clone()),
                crate::transport::CaptureRange::Full,
            )
            .unwrap();
        if captured.text.contains(&marker)
            && captured
                .text
                .contains("Provider exited; this pane no longer accepts input.")
        {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "worker must reach its inert exit wrapper: {}",
            captured.text
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert_eq!(
        transport.pane_is_dead(&worker.pane_id).unwrap(),
        Some(false)
    );
    let worker_pid = worker.child_pid.unwrap();
    assert!(crate::platform::process::pid_is_alive(worker_pid));
    let state = json!({
        "team_key": "round2-owned", "active_team_key": "round2-owned",
        "session_name": session.as_str(), "tmux_socket": endpoint.to_str().unwrap(),
        "generation": "g", "is_external_leader": true,
        "agents": {"assistant": {
            "status": "running", "provider": "pi", "model": "openai-codex/gpt-6-luna", "effort": "max",
            "window": "assistant", "pane_id": worker.pane_id.as_str(), "pane_pid": worker_pid,
            "pane_birth_identity": crate::platform::reaper::current_birth(worker_pid).expect("live worker birth")
        }}
    });
    crate::state::persist::save_runtime_state(&workspace, &state).unwrap();
    let result =
        shutdown_with_transport_and_state(&workspace, true, None, &transport, Some(state))
            .unwrap();
    assert_eq!(result["ok"], true, "{result}");
    assert_eq!(
        result["residuals"],
        json!({"sessions": [], "processes": [], "owned_files": []}),
        "{result}"
    );
    assert!(!transport.has_session(&session).unwrap());
    assert!(!crate::platform::process::pid_is_alive(worker_pid));
    assert!(transport.has_session(&foreign).unwrap());
    assert!(crate::platform::process::pid_is_alive(
        foreign_worker.child_pid.unwrap()
    ));
}

#[test]
fn leader_process_protection_does_not_alias_panes_across_endpoints() {
    let state = json!({
        "team_owner": {"pane_id": "%2"},
        "leader_receiver": {"pane_id": "%2", "tmux_socket": "/tmp/s4-host-only.sock"}
    });
    let table = [(10, 1), (20, 10), (30, 10), (31, 30)]
        .into_iter()
        .map(|(pid, ppid)| ProcessInfo {
            pid,
            ppid,
            pgid: None,
            session: None,
            command: String::new(),
        })
        .collect::<Vec<_>>();
    for (endpoint, pane_pid, should_protect) in [
        ("/tmp/s4-worker-only.sock", 20, false),
        ("/tmp/s4-host-only.sock", 30, true),
    ] {
        let transport = OfflineTransport::new()
            .with_tmux_endpoint(endpoint)
            .with_targets(vec![PaneInfo {
                pane_id: PaneId::new("%2"),
                session: SessionName::new("ordinary-session"),
                window_index: None,
                window_name: None,
                pane_index: None,
                tty: None,
                current_command: None,
                current_path: None,
                active: true,
                pane_pid: Some(pane_pid),
                leader_env: BTreeMap::new(),
            }]);
        let mut protected = ShutdownProtection::default();
        extend_protection_with_leader_panes(&mut protected, &transport, &state, &table);
        assert_eq!(protected.pids.contains(&pane_pid), should_protect);
        assert_eq!(
            protected.pids.contains(&31),
            should_protect,
            "leader descendants"
        );
        assert_eq!(
            protected.pids.contains(&10),
            should_protect,
            "leader's server"
        );
    }
}

#[test]
fn audit_write_failure_skips_destructive_kill() {
    let root =
        std::env::temp_dir().join(format!("ta-kill-audit-fail-{}", std::process::id()));
    let blocked_parent = root.join("not-a-directory");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(&blocked_parent, b"file").unwrap();
    let event_log = crate::event_log::EventLog::at(blocked_parent.join("events.jsonl"));
    let session = SessionName::new("team-audit-fail");
    let transport = OfflineTransport::new()
        .with_session_present(true)
        .with_targets(vec![PaneInfo {
            pane_id: PaneId::new("%1"),
            session: session.clone(),
            window_index: Some(0),
            window_name: None,
            pane_index: Some(0),
            tty: None,
            current_command: None,
            current_path: None,
            active: true,
            pane_pid: None,
            leader_env: BTreeMap::new(),
        }]);
    let cleanup = bare_shutdown_socket_cleanup(
        Path::new("/tmp/team-agent-test"),
        &transport,
        &json!({
            "is_external_leader": true,
            "tmux_socket_source": "leader_env",
            "session_name": "team-audit-fail",
        }),
        &event_log,
        &Default::default(),
    );

    assert!(
        !transport.calls().contains(&"kill_session"),
        "an unaudited destructive call must not execute"
    );
    assert!(cleanup
        .error
        .as_deref()
        .is_some_and(|error| error.contains("ownership is unknown")));
    let _ = std::fs::remove_dir_all(root);
}
