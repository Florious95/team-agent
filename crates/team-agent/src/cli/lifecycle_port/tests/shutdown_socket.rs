use super::super::shutdown_ownership::{OwnedShutdownEndpoint, cleanup_owned_empty_endpoint, owned_shutdown_endpoint};
use std::path::Path;
use serde_json::json;

use crate::transport::test_support::OfflineTransport;
use crate::transport::{PaneId, PaneInfo};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;

#[test]
fn shutdown_socket_selection_rejects_shared_external_and_false_workspace_sources() {
    let workspace = Path::new("/tmp").join(format!("ta-shutdown-select-{}-{}",
        std::process::id(), chrono::Utc::now().timestamp_nanos_opt().unwrap()));
    std::fs::create_dir(&workspace).unwrap();
    let workspace = workspace.canonicalize().unwrap();
    let name = crate::tmux_backend::socket_name_for_workspace(&workspace);
    let transport = OfflineTransport::new();
    let selected = json!({"tmux_socket": name, "tmux_socket_source": "workspace"});
    assert!(owned_shutdown_endpoint(&workspace, &selected, &transport).is_some());
    for delta in [
        json!({"is_external_leader": true}),
        json!({"tmux_socket_source": "leader_env"}),
        json!({"tmux_socket": "default"}),
        json!({"tmux_socket": "/foreign/ta-not-this-workspace"}),
        json!({"tmux_socket_source": "shared"}),
    ] {
        let mut state = selected.clone();
        state.as_object_mut().unwrap().extend(delta.as_object().unwrap().clone());
        assert!(owned_shutdown_endpoint(&workspace, &state, &transport).is_none());
    }
    std::fs::remove_dir(workspace).unwrap();
}

#[test]
fn shutdown_socket_cleanup_removes_only_dead_socket_and_reports_live_residual() {
    let root = Path::new("/tmp").join(format!("ta-root-shutdown-{}-{}",
        std::process::id(), chrono::Utc::now().timestamp_nanos_opt().unwrap()));
    std::fs::create_dir(&root).unwrap();
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
    let root = root.canonicalize().unwrap();
    let path = root.join("owned.sock");
    let endpoint = OwnedShutdownEndpoint {
        endpoint: path.display().to_string(), socket_file: Some(path.clone()),
    };
    let log = crate::event_log::EventLog::new(&root);
    let transport = OfflineTransport::new();
    let listener = UnixListener::bind(&path).unwrap();
    let live = cleanup_owned_empty_endpoint(&transport, &endpoint, &log);
    assert_eq!(live.residual_files, vec![path.display().to_string()]);
    assert!(live.removed_files.is_empty());
    assert!(path.exists());
    drop(listener);
    let dead = cleanup_owned_empty_endpoint(&transport, &endpoint, &log);
    assert_eq!(dead.removed_files, vec![path.display().to_string()]);
    assert!(dead.residual_files.is_empty());
    assert!(dead.error.is_none());
    assert!(!path.exists());
    assert!(!transport.calls().contains(&"kill_server"));
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn shutdown_socket_cleanup_preserves_sibling_and_unknown_session_probe() {
    let root = Path::new("/tmp").join(format!("ta-shutdown-sibling-{}-{}",
        std::process::id(), chrono::Utc::now().timestamp_nanos_opt().unwrap()));
    std::fs::create_dir(&root).unwrap();
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
    let root = root.canonicalize().unwrap();
    let path = root.join("owned.sock");
    drop(UnixListener::bind(&path).unwrap());
    let endpoint = OwnedShutdownEndpoint {
        endpoint: path.display().to_string(), socket_file: Some(path.clone()),
    };
    let log = crate::event_log::EventLog::new(&root);
    let sibling = OfflineTransport::new().with_targets(vec![PaneInfo {
        pane_id: PaneId::new("%1"), session: crate::transport::SessionName::new("foreign"),
        window_index: None, window_name: None, pane_index: None, tty: None,
        current_command: None, current_path: None, active: true, pane_pid: None,
        leader_env: std::collections::BTreeMap::new(),
    }]);
    let kept = cleanup_owned_empty_endpoint(&sibling, &endpoint, &log);
    assert_eq!(kept.remaining_sessions, vec!["foreign".to_string()]);
    assert!(kept.removed_files.is_empty());
    assert!(path.exists());
    let failed = OfflineTransport::new().with_list_targets_error("unknown");
    let refused = cleanup_owned_empty_endpoint(&failed, &endpoint, &log);
    assert!(refused.error.is_some());
    assert_eq!(refused.residual_files, vec![path.display().to_string()]);
    assert!(path.exists());
    assert!(!sibling.calls().contains(&"kill_server"));
    assert!(!failed.calls().contains(&"kill_server"));
    std::fs::remove_dir_all(root).unwrap();
}
