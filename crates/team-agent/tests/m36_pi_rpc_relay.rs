//! backend:terminal/pi-rpc-relay — refusal at the public attach boundary.
#![cfg(unix)]
#[path = "support/temp_workspace.rs"]
mod temp_workspace;

use serde_json::json;
use std::{
    fs,
    io::ErrorKind,
    os::unix::{
        fs::{symlink, PermissionsExt},
        net::UnixListener,
    },
    path::Path,
    process::Command,
};
use temp_workspace::TempWorkspace;

fn refused(root: &Path, seat: &str) {
    let out = Command::new(env!("CARGO_BIN_EXE_team-agent"))
        .env_clear()
        .env("HOME", root)
        .env("TMPDIR", root)
        .env("PATH", "/usr/bin:/bin")
        .current_dir(root)
        .args(["pi-rpc", "attach", seat, "--team", "current"])
        .output()
        .unwrap();
    let diagnostic = String::from_utf8_lossy(&out.stderr).to_lowercase();
    assert!(!out.status.success());
    assert!(
        out.stdout.is_empty(),
        "handshake or summary leaked: {out:?}"
    );
    assert!(
        !diagnostic.is_empty()
            && diagnostic.len() < 8192
            && !diagnostic.contains("unknown command")
            && !diagnostic.contains("private_canary"),
        "{diagnostic}"
    );
}

#[test]
fn absent_seat_never_opens_a_new_session_or_prints_a_json_summary() {
    let root = TempWorkspace::new("m36", "missing");
    for seat in ["echo", "leader"] {
        refused(&root, seat);
    }
    assert!(!root.join(".team/runtime/state.json").exists());
}

#[test]
fn attach_refuses_a_symlink_and_an_unverified_unix_peer_before_transmitting() {
    let root = TempWorkspace::new("m36", "attach");
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    let socket = root.join("decoy");
    let listener = UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600)).unwrap();
    let link = root.join("link");
    symlink(&socket, &link).unwrap();
    fs::create_dir_all(root.join(".team/runtime")).unwrap();
    for path in [&link, &socket] {
        let mark = json!({"v":1,"generation":"g","socket":path});
        let state = json!({"active_team_key":"current","teams":{"current":{
            "team_key":"current","team_id":"current","status":"running","tmux_socket":root.join("dead"),
            "agents":{"echo":{"provider":"pi","cli_args":["--mode","rpc"],"status":"running",
                "station_instance_id":"PRIVATE_CANARY","pi_rpc":mark,"pane_id":"%3","pane_pid":99999999}},
            "leader_receiver":{"provider":"pi","leader_session_uuid":"PRIVATE_CANARY","owner_epoch":2,
                "pi_rpc":mark,"pane_id":"%1","pane_pid":99999998}}}});
        fs::write(root.join(".team/runtime/state.json"), state.to_string()).unwrap();
        for seat in ["echo", "leader"] {
            refused(&root, seat);
            assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
            assert!(link.is_symlink() && socket.exists());
        }
    }
}
