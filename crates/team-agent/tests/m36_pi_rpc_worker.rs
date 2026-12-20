//! backend:lifecycle/pi-rpc-worker — launch selection and restart preflight, without spawning Pi.
#[path = "support/temp_workspace.rs"]
mod temp_workspace;

use serde_json::{json, Value};
use std::{fs, path::Path, process::Command};
use temp_workspace::TempWorkspace;

fn preview(root: &Path, args: &[&str]) -> Value {
    let output = Command::new(env!("CARGO_BIN_EXE_team-agent"))
        .current_dir(root.join("work"))
        .env_clear()
        .env("HOME", root)
        .env("PATH", "/usr/bin:/bin")
        .args(args)
        .output()
        .unwrap();
    let v: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(v["ok"], output.status.success());
    v
}

#[test]
fn named_adoption_replaces_or_clears_the_complete_rpc_launch_without_editing_source() {
    let root = TempWorkspace::new("m36", "adopt");
    fs::create_dir(root.join("work")).unwrap();
    let role = root.join("echo.md");
    let source = "---\nprovider: pi\ncli_args:\n  - --offline\n  - --mode\n  - rpc\n---\nRole\n";
    fs::write(&role, source).unwrap();
    for (patch, expected) in [
        (None, json!(["--offline", "--mode", "rpc"])),
        (Some(r#"["--no-skills"]"#), json!(["--no-skills"])),
        (Some("[]"), Value::Null),
    ] {
        let mut args = vec![
            "start",
            "echo",
            "--role-file",
            role.to_str().unwrap(),
            "--dry-run",
            "--json",
        ];
        if let Some(value) = patch {
            args.extend(["--cli-args", value]);
        }
        let p = preview(&root, &args);
        let step = &p["steps"][0];
        assert_eq!(step["op"], "adopted", "{p}");
        assert_eq!(step["declaration"]["provider"], "pi");
        assert_eq!(step["declaration"]["cli_args"], expected);
        assert_eq!(fs::read_to_string(&role).unwrap(), source);
        assert!(fs::read_dir(root.join("work")).unwrap().next().is_none());
    }
}

#[test]
fn rpc_text_in_standing_duties_does_not_enable_the_relay() {
    let root = TempWorkspace::new("m36", "duties");
    fs::create_dir(root.join("work")).unwrap();
    let p = preview(
        &root,
        &[
            "start",
            "echo",
            "--provider",
            "pi",
            "--json",
            "--dry-run",
            "--",
            "--mode",
            "rpc",
        ],
    );
    assert_eq!(p["ok"], true, "{p}");
    let declaration = &p["steps"][0]["declaration"];
    assert_eq!(declaration["provider"], "pi");
    assert!(declaration["cli_args"].is_null() && declaration["pi_rpc"].is_null());
}

#[test]
fn single_and_team_restart_validate_current_role_before_replacing_any_binding() {
    let root = TempWorkspace::new("m36", "restart");
    let work = root.join("work");
    fs::create_dir_all(work.join(".team/runtime")).unwrap();
    fs::create_dir(work.join("agents")).unwrap();
    fs::write(work.join("TEAM.md"), "---\nteam_id: current\n---\nTeam\n").unwrap();
    let old = json!({"active_team_key":"current","teams":{"current":{"team_key":"current","team_id":"current",
        "status":"running","generation":"a","tmux_socket":root.join("tmux"),"session_name":"team-current",
        "agents":{"echo":{"provider":"pi","status":"running","pane_id":"%0","pane_pid":99999999,"window":"echo","spawned_at":"2025-01-21T11:11:11Z",
            "cli_args":["--mode","rpc"],"pi_rpc":{"v":1,"generation":"before","socket":root.join("rpc")}}}}}});
    let state = work.join(".team/runtime/state.json");
    fs::write(&state, old.to_string()).unwrap();
    for invalid in [false, true] {
        let mode = if invalid { "json" } else { "rpc" };
        fs::write(
            work.join("agents/echo.md"),
            format!("---\nprovider: pi\ncli_args:\n  - --mode\n  - {mode}\n---\nRole\n"),
        )
        .unwrap();
        for mut args in [vec!["agent", "restart", "echo"], vec!["restart"]] {
            args.extend([
                "--team",
                "current",
                "--session",
                "preserve",
                "--dry-run",
                "--json",
            ]);
            let p = preview(&root, &args);
            assert_eq!(p["ok"], !invalid, "{p}");
            if invalid {
                assert!(p.to_string().replace('-', "_").contains("cli_args"), "{p}");
            }
            assert_eq!(fs::read_to_string(&state).unwrap(), old.to_string());
        }
    }
}
