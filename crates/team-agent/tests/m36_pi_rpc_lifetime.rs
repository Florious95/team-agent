//! backend:continuity/pi-rpc-lifetime — a real, live pane is NOT a live RPC seat.
#![cfg(unix)]
#[path = "support/hermetic.rs"]
mod hermetic;

use serde_json::{json, Value};
use std::{fs, process::Command};

#[test]
fn a_live_carrier_without_the_relay_is_not_online_and_is_not_reaped_by_observation() {
    let env = hermetic::HermeticTestEnv::for_subprocess_with_leader("rpclife");
    let root = env.root();
    let mut worker = json!({"status":"running","window":"echo","provider":"pi"});
    env.bind_worker(&mut worker);
    let socket = worker["native_endpoint"].clone();
    let pane = worker["pane_id"].clone();
    let session = "fixture-caller";
    worker["session_name"] = json!(session);
    worker["tmux_socket"] = socket.clone();
    let renamed = Command::new(hermetic::fixture_tmux_binary())
        .env_clear()
        .env("HOME", env.home())
        .args([
            "-S",
            socket.as_str().unwrap(),
            "rename-window",
            "-t",
            pane.as_str().unwrap(),
            "echo",
        ])
        .status()
        .unwrap();
    assert!(renamed.success());
    let snapshot = Command::new(hermetic::fixture_tmux_binary())
        .env_clear()
        .env("HOME", env.home())
        .args([
            "-S",
            socket.as_str().unwrap(),
            "list-panes",
            "-a",
            "-F",
            "#{session_name}:#{window_name}:#{pane_id}:#{pane_pid}",
        ])
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8(snapshot.stdout).unwrap().trim(),
        format!(
            "{session}:echo:{}:{}",
            pane.as_str().unwrap(),
            worker["pane_pid"]
        )
    );
    let mut state = json!({"active_team_key":"current","session_name":session,"tmux_socket":socket,
        "teams":{"current":{"team_id":"current","team_key":"current","status":"running",
         "session_name":session,"tmux_socket":socket,"agents":{"echo":worker}}}});
    fs::create_dir_all(root.join(".team/runtime")).unwrap();
    let file = root.join(".team/runtime/state.json");
    let observe = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_team-agent"))
            .env_clear()
            .env("HOME", env.home())
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("TMPDIR", root)
            .env("LANG", "en_US.UTF-8")
            .current_dir(root)
            .args(args)
            .args(["--team", "current", "--json"])
            .output()
            .unwrap();
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    fs::write(&file, state.to_string()).unwrap();
    let control = observe(&["status", "echo"]);
    assert_eq!(
        control["nodes"][0]["runtime_status"], "running",
        "invalid live-pane control: {control}"
    );
    let row = &mut state["teams"]["current"]["agents"]["echo"];
    row["cli_args"] = json!(["--mode", "rpc"]);
    row["pi_rpc"] = json!({"v":1,"generation":"g","socket":root.join("missing")});
    fs::write(&file, state.to_string()).unwrap();
    for args in [vec!["status", "echo"], vec!["status", "echo", "--detail"]] {
        let report = observe(&args);
        let node = &report["nodes"][0];
        assert_eq!(node["name"], "echo", "{report}");
        assert_ne!(node["runtime_status"], "running", "{report}");
        assert_ne!(node["activity"], "idle");
    }
    let locate = observe(&["locate"]);
    assert!(
        locate["endpoints"].as_array().unwrap().is_empty(),
        "{locate}"
    );
    let doctor = observe(&["doctor"]);
    assert_eq!(doctor["ok"], false);
    assert_eq!(fs::read_to_string(&file).unwrap(), state.to_string());
    let mut still_there = Value::Object(Default::default());
    env.bind_worker(&mut still_there);
    assert_eq!(still_there["pane_id"], pane);
    assert_eq!(
        still_there["pane_birth_identity"],
        worker["pane_birth_identity"]
    );
}
