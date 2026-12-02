use super::super::shutdown::{ShutdownClosureInput, retain_native_shutdown_receipts, shutdown_closure};
use super::super::shutdown_residuals::{extend_protection_with_native_failures, native_failure_panes};
use std::path::Path;
use crate::cli::types::CliError;
use serde_json::json;
use crate::lifecycle::reaper::ShutdownProtection;
use crate::platform::process_table::ProcessRow as ProcessInfo;

#[test]
fn native_failure_receipts_survive_later_shutdown_timeout() {
    let receipts = vec![json!({"agent_id":"healthy","status":"stopped","outcome":"Committed"}),
        json!({"agent_id":"draft","status":"failed","effect":"NoEffect","needs_recovery":false})];
    let result = retain_native_shutdown_receipts(Err(CliError::Runtime("shutdown timeout: refresh_provider_sessions".into())), &receipts).unwrap();
    assert_eq!(result["ok"], false);
    assert_eq!(result["native_receipts"], json!(receipts));
    assert!(result["error"].as_str().unwrap().contains("refresh_provider_sessions"));
    assert!(retain_native_shutdown_receipts(Err(CliError::Runtime("legacy timeout".into())), &[]).is_err());
}

#[test]
fn native_failure_panes_do_not_alias_other_sockets_or_successful_seats() {
    let transport = crate::tmux_backend::TmuxBackend::for_tmux_endpoint("/tmp/native-stop-a.sock");
    let receipts = vec![
        json!({"status":"failed","endpoint":"/tmp/native-stop-a.sock","pane_id":"%1"}),
        json!({"status":"failed","endpoint":"/tmp/native-stop-b.sock","pane_id":"%2"}),
        json!({"status":"stopped","endpoint":"/tmp/native-stop-a.sock","pane_id":"%3"}),
    ];
    assert_eq!(native_failure_panes(&receipts, &transport),
        std::collections::BTreeSet::from(["%1".to_string()]));
}

#[test]
fn native_failure_process_protection_preserves_server_but_not_sibling_tree() {
    let transport = crate::tmux_backend::TmuxBackend::for_tmux_endpoint("/tmp/native-stop-a.sock");
    let table = [(10, 1), (20, 10), (21, 20), (30, 10)].into_iter()
        .map(|(pid, ppid)| ProcessInfo { pid, ppid, pgid: None, session: None, command: String::new() }).collect::<Vec<_>>();
    let mut protected = ShutdownProtection::default();
    extend_protection_with_native_failures(&mut protected,
        &[json!({"status":"failed","process_pid":20}), json!({"status":"stopped","process_pid":30})],
        &transport, &table);
    for pid in [10, 20, 21] { assert!(protected.contains_pid(pid)); }
    assert!(!protected.contains_pid(30));
}

#[cfg(unix)]
#[test]
fn native_failure_panes_preserve_the_same_socket_through_a_path_alias() {
    let root = Path::new("/tmp").join(format!("native-stop-alias-{}-{}", std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
    std::fs::create_dir_all(root.join("real")).unwrap();
    std::os::unix::fs::symlink(root.join("real"), root.join("alias")).unwrap();
    let socket = root.join("real/owned.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let transport = crate::tmux_backend::TmuxBackend::for_tmux_endpoint(root.join("alias/owned.sock").to_str().unwrap());
    assert_eq!(native_failure_panes(&[json!({"status":"failed","endpoint":socket,"pane_id":"%4"})], &transport),
        std::collections::BTreeSet::from(["%4".to_string()]));
    drop(listener);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a14_shutdown_closure_table_preserves_all_fences() {
    let verified = ShutdownClosureInput {
        target_named: true, listing_known: true, listed_gone: true,
        endpoint_matches: true, absence_verified: true, carriers_gone: true,
        ..ShutdownClosureInput::default()
    };
    assert_eq!(shutdown_closure(verified), (true, true), "V: dead or reused carriers");
    assert_eq!(shutdown_closure(ShutdownClosureInput {
        killed: true, ..ShutdownClosureInput::default()
    }), (true, true), "K: existing successful kill path");
    for (name, input) in [
        ("no target", ShutdownClosureInput { target_named: false, ..verified }),
        ("failed enumeration", ShutdownClosureInput { listing_known: false, ..verified }),
        ("not Gone", ShutdownClosureInput { listed_gone: false, ..verified }),
        ("wrong endpoint", ShutdownClosureInput { endpoint_matches: false, ..verified }),
        ("has_session error/unverified absence", ShutdownClosureInput { absence_verified: false, ..verified }),
        ("carrier not gone", ShutdownClosureInput { carriers_gone: false, ..verified }),
    ] {
        assert_eq!(shutdown_closure(input), (false, false), "{name}");
    }
    for killed in [false, true] {
        let base = ShutdownClosureInput { killed, ..verified };
        for (name, input) in [
            ("native failure/audit or kill error", ShutdownClosureInput { kill_error: true, ..base }),
            ("Unknown or stopped Possible carrier", ShutdownClosureInput { kill_error: true, carriers_gone: false, ..base }),
            ("session residual", ShutdownClosureInput { session_residuals: true, ..base }),
            ("process residual", ShutdownClosureInput { process_residuals: true, ..base }),
            ("owned-file residual", ShutdownClosureInput { file_residuals: true, ..base }),
        ] {
            assert_eq!(shutdown_closure(input), (false, false), "{name}, K={killed}");
        }
        assert_eq!(shutdown_closure(ShutdownClosureInput { spared: true, ..base }),
            (killed, false), "protected/foreign/unknown target, K={killed}");
        assert_eq!(shutdown_closure(ShutdownClosureInput { degraded: true, ..base }),
            (true, false), "probe/ps/lsof degradation, K={killed}");
    }
}
