//! backend:leader/pi-rpc-leader — launcher admission must precede execution.
#[path = "support/temp_workspace.rs"]
mod temp_workspace;

use std::{fs, process::Command};
use temp_workspace::TempWorkspace;

fn refuse(extra: &[&str]) -> String {
    let home = TempWorkspace::new("m36", "leader");
    let work = home.join("work");
    fs::create_dir(&work).unwrap();
    // No provider or tmux binary is available. An invalid combination must be
    // rejected by the launcher, not accidentally fail during native startup.
    let out = Command::new(env!("CARGO_BIN_EXE_team-agent"))
        .env_clear()
        .env("PATH", &work)
        .env("HOME", home.path())
        .env("TMPDIR", home.path())
        .current_dir(&work)
        .arg("pi")
        .args(extra)
        .output()
        .unwrap();
    assert!(!out.status.success(), "{extra:?}");
    assert!(!work.join(".team/runtime/state.json").exists());
    let registry = home.join(".team-agent/leaders");
    if registry.is_dir() {
        assert!(fs::read_dir(registry).unwrap().all(|e| e
            .unwrap()
            .path()
            .extension()
            .is_none_or(|ext| ext != "json")));
    }
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stderr),
        String::from_utf8_lossy(&out.stdout)
    )
}

#[test]
fn rpc_cannot_reuse_a_caller_or_share_the_json_summary_channel() {
    for flags in [
        vec!["--attach"],
        vec!["--attach-existing"],
        vec!["--attach-session", "other"],
        vec!["--external-leader"],
        vec!["--allow-nested-attach"],
        vec!["--confirm"],
        vec!["--json"],
    ] {
        let mut args = flags.clone();
        args.extend(["--", "--mode", "rpc"]);
        let error = refuse(&args);
        assert!(
            error.contains(flags[0]) || error.to_lowercase().contains("rpc"),
            "{args:?}: {error}"
        );
        assert!(!error.contains("not found"), "{args:?}: {error}");
    }
}

#[test]
fn pi_leader_has_no_patch_or_alternate_rpc_spelling() {
    for args in [
        vec!["--", "--mode=rpc"],
        vec!["--", "--mode", "rpc", "--mode", "rpc"],
        vec!["--cli-args", "[]", "--", "--mode", "rpc"],
        vec!["--", "--mode", "rpc", "--cli-args", "[]"],
    ] {
        let error = refuse(&args);
        assert!(
            error.contains("--mode") || error.contains("--cli-args") || error.contains("rpc"),
            "{args:?}: {error}"
        );
        assert!(!error.contains("not found"), "{args:?}: {error}");
    }
}
