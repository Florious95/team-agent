//! Ordinary doctor on an unattached team and on a running Pi team.

use crate::framework::*;

#[test]
fn rec_002_doctor_checks() {
    let team_id = "rec002";
    let ws = TestWorkspace::new(team_id).with_fake_spec(&["a"]);
    let qs = quick_start_fake(&ws, team_id);
    assert!(quick_start_workers_available(&qs), "quick-start: {}", qs.stdout);
    seed_unattached_leader(&ws);

    let out = run_ta(
        &ws,
        &[
            "doctor",
            "--workspace",
            ws.path().to_str().unwrap(),
            "--json",
        ],
    );
    assert!(
        !out.is_success(),
        "running but unattached team must fail unified doctor; stdout={} stderr={}",
        out.stdout,
        out.stderr
    );
    let j = out.json();
    assert_json_field_eq_bool(&j, "/ok", false);
    assert_json_field_eq_str(&j, "/schema", "team-agent.doctor.v1");
    assert_eq!(doctor_link(&j, "L2")["status"], "PASS", "the tmux host must be reachable: {j}");
    assert_eq!(
        doctor_link(&j, "L6")["status"],
        "FAIL",
        "unattached host doctor must retain leader_not_attached issue: {j}"
    );
    let repair = &j["next_action"];
    let argv: Vec<&str> = repair["argv"]
        .as_array()
        .map(|argv| argv.iter().filter_map(serde_json::Value::as_str).collect())
        .unwrap_or_default();
    assert!(
        argv.get(1) == Some(&"claim-leader")
            && argv.contains(&"--workspace")
            && argv.windows(2).any(|pair| pair == ["--team", team_id])
            && repair["context"] == "from the current leader terminal",
        "unattached host doctor must retain the attachment repair: {j}"
    );

    let comms = run_ta(
        &ws,
        &[
            "doctor",
            "--workspace",
            ws.path().to_str().unwrap(),
            "--gate",
            "comms",
            "--json",
        ],
    );
    assert!(
        !comms.is_success(),
        "unattached comms gate must fail: {comms:?}"
    );
    let comms_json = comms.json();
    assert_json_field_eq_bool(&comms_json, "/ok", false);
    assert_json_field_eq_str(&comms_json, "/checks/receiver_binding/status", "fail");

    let _ = run_ta(
        &ws,
        &[
            "stop",
            "--workspace",
            ws.path().to_str().unwrap(),
            "--json",
        ],
    );
}

/// Only the provider is scripted. The CLI launches the seat and its actual
/// stdio server publishes the handshake from inside the worker pane.
#[cfg(unix)]
#[test]
fn pi_worker_with_live_mcp_passes_doctor() {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

    let ws = TestWorkspace::new("rec002pi").with_owned_caller();
    let pi = ws.path().join("pi");
    let script = ws.path().join("pi.py");
    let host = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/support/pi_host.js");
    fs::write(&pi, format!("#!/bin/sh\nexec node '{host}' python3 '{}' \"$@\"\n", script.display())).unwrap();
    fs::write(&script, r#"import json, os, subprocess, sys, termios

if sys.argv[1] == "--version":
    print("0.84.4")
elif sys.argv[1] == "--list-models":
    print("provider model\nfixture test-model")
else:
    # A Pi editor: bracketed paste on, no canonical input line, two rulers with the footer below.
    mode = termios.tcgetattr(0)
    mode[3] &= ~termios.ICANON
    termios.tcsetattr(0, termios.TCSANOW, mode)
    print("\x1b[?2004h", "─" * 60, "", "─" * 60, " ~/fake  0.0%/200k  fake-model", sep="\n", end="", flush=True)
    with open(sys.argv[sys.argv.index("-e") + 1]) as extension:
        server = json.loads(extension.readline().split("=", 1)[1].strip().rstrip(";"))
    # Start on first load, without waiting for a runtime state file.
    with subprocess.Popen([server["command"], *server["args"]], text=True,
                          stdin=subprocess.PIPE, stdout=subprocess.PIPE) as mcp:
        def rpc(i, method, **params):
            print(json.dumps(dict(jsonrpc="2.0", id=i, method=method, params=params)),
                  file=mcp.stdin, flush=True)
            return json.loads(mcp.stdout.readline())["result"]
        rpc(1, "initialize")
        rpc(2, "tools/list")
        ready = os.path.join(os.path.dirname(extension.name), "editor-submit-ready")
        with open(ready, "w") as marker:
            marker.write(server["editorSubmitGeneration"])
        for line in sys.stdin:
            if "doctor-ping" in line:
                rpc(3, "tools/call", name="send_message",
                    arguments={"to": "leader", "content": "doctor-pong"})
                break
        mcp.wait()
"#).unwrap();
    fs::set_permissions(&pi, fs::Permissions::from_mode(0o700)).unwrap();
    let path = format!("{}:{}", ws.path().display(), std::env::var("PATH").unwrap());
    let start = run_ta_env(&ws, &[
        "start", "worker", "--provider", "pi", "--model", "fixture/test-model",
        "--effort", "high", "--team", "rec002pi", "--json",
    ], &[("PATH", &path)]);
    assert!(start.is_success(), "{start:?}");
    let state = ws.read_state();
    ws.register_owned_tmux_socket(std::path::Path::new(state["tmux_socket"].as_str().unwrap()));
    let handshakes = ws.path().join(".team/runtime/mcp-handshakes");
    wait_for_or_panic(
        "immediate Pi MCP handshake bound to rec002pi/worker",
        || {
            fs::read_dir(&handshakes)
                .into_iter()
                .flatten()
                .flatten()
                .filter(|file| file.path().extension().is_some_and(|ext| ext == "json"))
                .filter_map(|file| fs::read(file.path()).ok())
                .filter_map(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
                .any(|receipt| receipt["owner"] == "rec002pi" && receipt["agent"] == "worker")
        },
        Duration::from_secs(30),
    );

    let status = run_ta(&ws, &["status", "--team", "rec002pi"]);
    let doctor = run_ta(&ws, &["doctor", "--team", "rec002pi", "--json"]);
    let send = run_ta(&ws, &["send", "--detail", "worker", "doctor-ping", "--team", "rec002pi", "--json"]);
    assert_eq!(send.json()["delivery"], "physical", "{send:?}");
    let mut capture = std::process::Command::new(hermetic_guard::fixture_tmux_binary());
    ws.caller.as_ref().unwrap().configure_command(&mut capture);
    capture.args(["capture-pane", "-p"]);
    wait_for_or_panic("live reply on the leader pane", || {
        let output = capture.output().unwrap();
        output.status.success() && String::from_utf8_lossy(&output.stdout).contains("doctor-pong")
    }, Duration::from_secs(10));
    let inbox = run_ta(&ws, &["inbox", "leader", "-n", "1", "--team", "rec002pi", "--json"]);
    let stop = run_ta(&ws, &["stop", "--team", "rec002pi", "--json"]);
    assert!(stop.is_success(), "{stop:?}");
    let receipt = &stop.json()["steps"][0];
    assert_eq!(receipt["session_closed"], true);
    for key in ["owned_files", "processes", "sessions"] {
        assert!(receipt["residuals"][key].as_array().unwrap().is_empty());
    }
    let reply = &inbox.json()["messages"][0];
    assert_eq!(reply["sender"], "worker");
    assert_eq!(reply["recipient"], "leader");
    assert_eq!(reply["content"], "doctor-pong");
    assert!(status.is_success() && status.stdout.contains("runtime_status: running"), "{status:?}");
    let report = doctor.json();
    let links = report["links"].as_array().unwrap();
    assert_eq!(links.len(), 6);
    for link in links.iter().filter(|link| link["id"] != "L2") {
        assert_eq!(link["status"], "PASS", "{link}");
    }
    let host = doctor_link(&report, "L2");
    assert_eq!(host["status"], "PASS", "doctor exit={} ok={}: {}",
        doctor.exit_code, report["ok"], host["message"]);
    assert!(!host["message"].as_str().unwrap().contains("helper loaded image unverified"));
    assert_eq!(report["ok"], true);
    assert_eq!(doctor.exit_code, 0);
}
