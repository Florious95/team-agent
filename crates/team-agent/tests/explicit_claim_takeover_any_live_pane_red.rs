//! Bug 3 RED: explicit claim-leader/takeover are operator recovery commands.
//!
//! A live caller pane is enough. The pane must not be rejected because tmux reports
//! `pane_current_command=node` for an npm-launched Codex process.

#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::Output;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use team_agent::messaging::leader_channel::{resolve_live_leader_channel, LeaderChannelResolution};

#[path = "support/hermetic.rs"]
mod hermetic;
use hermetic::HermeticTestEnv;

#[test]
#[serial_test::serial(env)]
fn claim_leader_and_takeover_accept_live_node_caller_pane() {
    let real_registry = HermeticTestEnv::real_home_registry_snapshot();
    let hermetic = HermeticTestEnv::enter("explicit-claim-takeover");
    let ws = hermetic.workspace("any-live-pane");
    seed_runtime_state(&ws);
    // The npm-launched Codex leader pane reports pane_current_command=node.
    // Its provider comes from the live pane process (an interpreter running
    // the codex entrypoint script), never the pane's command name.
    let socket = hermetic::short_tmux_socket("node-claim");
    std::fs::write(
        ws.join("codex.js"),
        r#"
const fs = require('fs');
const {spawnSync} = require('child_process');
require('readline').createInterface({input: process.stdin}).on('line', verb => {
    if (!['claim-leader', 'takeover'].includes(verb)) return;
    const out = spawnSync(process.argv[2], [verb, '--workspace', process.cwd(),
        '--team', 'current', '--confirm', '--json']);
    fs.writeFileSync(verb + '.out', out.stdout);
    fs.writeFileSync(verb + '.err', out.stderr);
    fs.writeFileSync(verb + '.tmp', String(out.status));
    fs.renameSync(verb + '.tmp', verb + '.rc');
});
"#,
    )
    .unwrap();
    let tmux = |args: &[&str]| {
        let out = Command::new(hermetic::fixture_tmux_binary())
            .arg("-S")
            .arg(&socket)
            .args(["-f", "/dev/null"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    let pane = tmux(&[
        "new-session",
        "-d",
        "-P",
        "-F",
        "#{pane_id}",
        "-c",
        ws.to_str().unwrap(),
        "node",
        "codex.js",
        env!("CARGO_BIN_EXE_team-agent"),
    ]);
    hermetic.register_owned_tmux_socket(&socket);
    let run = |verb: &str| {
        use std::os::unix::process::ExitStatusExt;
        tmux(&["send-keys", "-t", &pane, verb, "Enter"]);
        let rc = ws.join(format!("{verb}.rc"));
        let deadline = Instant::now() + Duration::from_secs(20);
        while !rc.exists() {
            assert!(Instant::now() < deadline, "node failed to run {verb}");
            thread::sleep(Duration::from_millis(25));
        }
        let code = std::fs::read_to_string(rc).unwrap().parse::<i32>().unwrap();
        Output {
            status: std::process::ExitStatus::from_raw(code << 8),
            stdout: std::fs::read(ws.join(format!("{verb}.out"))).unwrap(),
            stderr: std::fs::read(ws.join(format!("{verb}.err"))).unwrap(),
        }
    };
    let claim = run("claim-leader");
    let mut failures = Vec::new();
    if let Some(failure) = cli_success_failure(
        &claim,
        "claim-leader must claim from any live caller pane, including pane_current_command=node",
    ) {
        failures.push(failure);
    }
    assert_single_registry_source(&hermetic, "claim-leader");

    let receiver = current_receiver(&ws);
    assert_eq!(receiver["pane_current_command"], "node");
    assert_eq!(receiver["provider"], "codex");
    assert_eq!(receiver["provider_attribution"], "attributed");
    let takeover = run("takeover");
    // e0652b62 retired `takeover`: it is refused before any effect and names
    // the replacement; the claim-leader registry entry is left unchanged.
    let refusal = format!(
        "{}{}",
        String::from_utf8_lossy(&takeover.stdout),
        String::from_utf8_lossy(&takeover.stderr)
    );
    if takeover.status.success()
        || !(refusal.contains("retired") && refusal.contains("claim-leader"))
    {
        failures.push(format!(
            "takeover must be a retired verb naming claim-leader; code={:?} output={refusal}",
            takeover.status.code()
        ));
    }
    assert_single_registry_source(&hermetic, "claim-leader");
    hermetic.assert_real_registry_unchanged(real_registry);

    assert!(
        failures.is_empty(),
        "explicit claim/takeover live-pane contract failed:\n{}",
        failures.join("\n\n")
    );
}

#[test]
#[serial_test::serial(env)]
fn cross_workspace_claims_reuse_live_nonce_and_internal_claim_preserves_grants() {
    let real_registry = HermeticTestEnv::real_home_registry_snapshot();
    let hermetic = HermeticTestEnv::for_subprocess_with_leader("shared-pane-nonce");
    let fixture = fixture_pane(&hermetic);
    let workspace_a = hermetic.workspace("external-a");
    let workspace_b = hermetic.workspace("external-b");
    let workspace_internal = hermetic.root().to_owned();
    for workspace in [&workspace_a, &workspace_b, &workspace_internal] {
        seed_runtime_state(workspace);
    }

    let live_nonce = || fixture_live_nonce(&fixture.socket, &fixture.pane).unwrap();
    let claim_a = claim_current(&hermetic, &workspace_a, &[]);
    assert!(
        cli_success_failure(&claim_a, "external workspace A claim").is_none(),
        "external workspace A claim failed: stdout={} stderr={}",
        String::from_utf8_lossy(&claim_a.stdout),
        String::from_utf8_lossy(&claim_a.stderr)
    );
    let first_nonce = live_nonce();
    assert!(
        !first_nonce.trim().is_empty(),
        "first claim must write a nonce"
    );

    let claim_b = claim_current(&hermetic, &workspace_b, &[]);
    assert!(
        cli_success_failure(&claim_b, "external workspace B claim").is_none(),
        "external workspace B claim failed: stdout={} stderr={}",
        String::from_utf8_lossy(&claim_b.stdout),
        String::from_utf8_lossy(&claim_b.stderr)
    );
    assert_eq!(
        live_nonce(),
        first_nonce,
        "second external claim must not rotate the shared live pane nonce"
    );

    let claim_internal = claim_current(&hermetic, &workspace_internal, &[]);
    assert!(
        cli_success_failure(&claim_internal, "internal workspace claim").is_none(),
        "internal workspace claim failed: stdout={} stderr={}",
        String::from_utf8_lossy(&claim_internal.stdout),
        String::from_utf8_lossy(&claim_internal.stderr)
    );
    assert_eq!(
        live_nonce(),
        first_nonce,
        "an internal claim must not rotate an external grant's live nonce"
    );

    let receiver_a = current_receiver(&workspace_a);
    let receiver_b = current_receiver(&workspace_b);
    assert_eq!(receiver_a["binding_nonce"], json!(first_nonce.trim()));
    assert_eq!(receiver_b["binding_nonce"], json!(first_nonce.trim()));

    // The pane cwd is the internal workspace, outside both external grants.
    let transport =
        team_agent::transport_factory::tmux_endpoint_transport(fixture.socket.to_str().unwrap());
    for (workspace, receiver) in [(&workspace_a, &receiver_a), (&workspace_b, &receiver_b)] {
        assert!(
            matches!(
                resolve_live_leader_channel(workspace, receiver, &transport),
                LeaderChannelResolution::Live(_)
            ),
            "external receiver must still resolve after internal claim: workspace={} receiver={receiver}",
            workspace.display()
        );
    }
    hermetic.assert_real_registry_unchanged(real_registry);
}

#[test]
#[serial_test::serial(env)]
fn concurrent_first_claims_persist_shared_conditional_write_winner() {
    let real_registry = HermeticTestEnv::real_home_registry_snapshot();
    let hermetic = HermeticTestEnv::for_subprocess_with_leader("shared-pane-nonce-concurrent");
    let fixture = fixture_pane(&hermetic);
    let workspace_a = hermetic.workspace("external-a");
    let workspace_b = hermetic.workspace("external-b");
    for workspace in [&workspace_a, &workspace_b] {
        seed_runtime_state(workspace);
    }

    assert!(fixture_live_nonce(&fixture.socket, &fixture.pane).is_none());
    let observers = hermetic.root().join("empty-observers");
    let arrivals = hermetic.root().join("set-option-arrivals");
    let set_log = hermetic.root().join("set-option.log");
    let wrapper = rendezvous_tmux_bin(hermetic.root());
    let path = format!("{}:{}", wrapper.display(), std::env::var("PATH").unwrap());
    let claim = |workspace: &Path, id: &str| {
        claim_current(
            &hermetic,
            workspace,
            &[
                ("PATH", &path),
                ("OBSERVER_ID", id),
                ("OBSERVER_ROOT", hermetic.root().to_str().unwrap()),
                ("OBSERVER_SOCKET", fixture.socket.to_str().unwrap()),
                ("OBSERVER_PANE", &fixture.pane),
            ],
        )
    };
    let (claim_a, claim_b) = thread::scope(|scope| {
        let handle_a = scope.spawn(|| claim(&workspace_a, "a"));
        let handle_b = scope.spawn(|| claim(&workspace_b, "b"));
        (
            handle_a.join().expect("claim A thread"),
            handle_b.join().expect("claim B thread"),
        )
    });

    assert!(
        cli_success_failure(&claim_a, "concurrent workspace A claim").is_none(),
        "concurrent workspace A claim failed: stdout={} stderr={}",
        String::from_utf8_lossy(&claim_a.stdout),
        String::from_utf8_lossy(&claim_a.stderr)
    );
    assert!(
        cli_success_failure(&claim_b, "concurrent workspace B claim").is_none(),
        "concurrent workspace B claim failed: stdout={} stderr={}",
        String::from_utf8_lossy(&claim_b.stdout),
        String::from_utf8_lossy(&claim_b.stderr)
    );

    assert!(
        observers.join("a").is_file() && observers.join("b").is_file(),
        "both claims must lock an empty first inventory before either write; observers={:?}",
        std::fs::read_dir(&observers)
            .map(|entries| entries
                .filter_map(|entry| entry.ok().map(|entry| entry.file_name()))
                .collect::<Vec<_>>())
            .unwrap_or_default()
    );
    assert!(
        arrivals.join("a").is_file() && arrivals.join("b").is_file(),
        "both claims must arrive at set-option before the nonce is published; arrivals={:?}",
        std::fs::read_dir(&arrivals)
            .map(|entries| entries
                .filter_map(|entry| entry.ok().map(|entry| entry.file_name()))
                .collect::<Vec<_>>())
            .unwrap_or_default()
    );

    let winner = fixture_live_nonce(&fixture.socket, &fixture.pane).unwrap();
    assert!(
        !winner.trim().is_empty(),
        "concurrent first claims must persist one live pane nonce"
    );

    let set_log_text = std::fs::read_to_string(&set_log).unwrap_or_default();
    let option_attempts = set_log_text
        .lines()
        .filter(|line| line.contains(" o=1 "))
        .count();
    let writes = set_log_text
        .lines()
        .filter(|line| line.starts_with("wrote "))
        .count();
    let already_set = set_log_text
        .lines()
        .filter(|line| line.starts_with("already_set "))
        .count();
    assert_eq!(
        option_attempts, 2,
        "both first claims must hit set-option -o after empty observation; log={set_log_text}"
    );
    assert_eq!(
        writes, 1,
        "only-if-unset must admit exactly one writer; log={set_log_text}"
    );
    assert_eq!(
        already_set, 1,
        "the losing first claim must take the already-set readback path; log={set_log_text}"
    );

    let receiver_a = current_receiver(&workspace_a);
    let receiver_b = current_receiver(&workspace_b);
    assert_eq!(receiver_a["binding_nonce"], json!(winner.trim()));
    assert_eq!(receiver_b["binding_nonce"], json!(winner.trim()));

    let transport =
        team_agent::transport_factory::tmux_endpoint_transport(fixture.socket.to_str().unwrap());
    for (workspace, receiver) in [(&workspace_a, &receiver_a), (&workspace_b, &receiver_b)] {
        assert!(
            matches!(
                resolve_live_leader_channel(workspace, receiver, &transport),
                LeaderChannelResolution::Live(_)
            ),
            "concurrent first-claim receiver must resolve Live: workspace={} receiver={receiver}",
            workspace.display()
        );
    }
    hermetic.assert_real_registry_unchanged(real_registry);
}

#[test]
#[serial_test::serial(env)]
fn shared_pane_after_external_and_internal_claims_repeats_mcp_send_and_report_result() {
    let real_registry = HermeticTestEnv::real_home_registry_snapshot();
    let hermetic = HermeticTestEnv::for_subprocess_with_leader("claim-comms");
    let parent = hermetic.root().to_owned();
    let fixture = fixture_pane(&hermetic);
    let internal_worker = HermeticTestEnv::for_subprocess_with_leader("internal");
    let worker_a = HermeticTestEnv::for_subprocess_with_leader("external-a");
    let worker_b = HermeticTestEnv::for_subprocess_with_leader("external-b");
    let workspace_a = worker_a.root().to_owned();
    let workspace_b = worker_b.root().to_owned();
    for (workspace, worker) in [
        (&parent, &internal_worker),
        (&workspace_a, &worker_a),
        (&workspace_b, &worker_b),
    ] {
        seed_comms_runtime_state(workspace, &fixture.session, &fixture.socket, worker);
    }

    let candidate = PathBuf::from(env!("CARGO_BIN_EXE_team-agent"))
        .canonicalize()
        .expect("canonicalize candidate team-agent");
    let claim_a = claim_current(&hermetic, &workspace_a, &[]);
    assert!(
        cli_success_failure(&claim_a, "external workspace A claim").is_none(),
        "external workspace A claim failed: stdout={} stderr={}",
        String::from_utf8_lossy(&claim_a.stdout),
        String::from_utf8_lossy(&claim_a.stderr)
    );
    let first_nonce = receiver_nonce(&workspace_a);
    assert!(
        !first_nonce.is_empty(),
        "first claim must persist a binding nonce"
    );

    let claim_b = claim_current(&hermetic, &workspace_b, &[]);
    assert!(
        cli_success_failure(&claim_b, "external workspace B claim").is_none(),
        "external workspace B claim failed: stdout={} stderr={}",
        String::from_utf8_lossy(&claim_b.stdout),
        String::from_utf8_lossy(&claim_b.stderr)
    );
    assert_eq!(
        receiver_nonce(&workspace_b),
        first_nonce,
        "second external claim must keep the shared live pane nonce"
    );
    assert_canonical_current_team_receiver(&workspace_a, "after external A claim");
    assert_canonical_current_team_receiver(&workspace_b, "after external B claim");

    // R-M3: no per-workspace coordinator is spawned any more (the daemon was retired; M1 send and
    // report are direct). The shared-pane claim, delivery and inbox-isolation oracles are unchanged.
    let mut mcp_a = spawn_worker_mcp(&worker_a, &candidate, &workspace_a);
    let mut mcp_b = spawn_worker_mcp(&worker_b, &candidate, &workspace_b);
    let pid = std::process::id();
    let round1 = [
        format!("CANARY_A1S_{pid}"),
        format!("CANARY_A1R_{pid}"),
        format!("CANARY_B1S_{pid}"),
        format!("CANARY_B1R_{pid}"),
    ];
    mcp_round(&mut mcp_a, &mut mcp_b, &round1);
    if let Err(capture) = wait_for_pane_tokens(&fixture.socket, &fixture.pane, &round1) {
        dump_comms_refusal(
            "round1",
            &workspace_a,
            &workspace_b,
            &fixture,
            &round1,
            &capture,
        );
        let missing = round1
            .iter()
            .filter(|token| !capture.contains(token.as_str()))
            .cloned()
            .collect::<Vec<_>>();
        panic!("fixture pane missing canaries {missing:?}; capture={capture:?}");
    }

    let claim_internal = claim_current(&hermetic, &parent, &[]);
    assert!(
        cli_success_failure(&claim_internal, "internal parent claim").is_none(),
        "internal parent claim failed: stdout={} stderr={}",
        String::from_utf8_lossy(&claim_internal.stdout),
        String::from_utf8_lossy(&claim_internal.stderr)
    );
    assert_eq!(
        receiver_nonce(&workspace_a),
        first_nonce,
        "internal claim must not rotate workspace A nonce"
    );
    assert_eq!(
        receiver_nonce(&workspace_b),
        first_nonce,
        "internal claim must not rotate workspace B nonce"
    );
    assert_canonical_current_team_receiver(&parent, "after internal parent claim");
    assert_canonical_current_team_receiver(&workspace_a, "after internal claim, workspace A");
    assert_canonical_current_team_receiver(&workspace_b, "after internal claim, workspace B");

    let round2 = [
        format!("CANARY_A2S_{pid}"),
        format!("CANARY_A2R_{pid}"),
        format!("CANARY_B2S_{pid}"),
        format!("CANARY_B2R_{pid}"),
    ];
    mcp_round(&mut mcp_a, &mut mcp_b, &round2);
    if let Err(capture) = wait_for_pane_tokens(&fixture.socket, &fixture.pane, &round2) {
        dump_comms_refusal(
            "round2",
            &workspace_a,
            &workspace_b,
            &fixture,
            &round2,
            &capture,
        );
        let missing = round2
            .iter()
            .filter(|token| !capture.contains(token.as_str()))
            .cloned()
            .collect::<Vec<_>>();
        panic!("fixture pane missing canaries {missing:?}; capture={capture:?}");
    }

    for token in round1.iter().chain(round2.iter()) {
        let in_a = inbox_contains_token(&workspace_a, token);
        let in_b = inbox_contains_token(&workspace_b, token);
        if token.contains("CANARY_A") {
            assert!(in_a, "workspace A inbox missing own token {token}");
            assert!(!in_b, "workspace B inbox leaked workspace A token {token}");
        } else {
            assert!(in_b, "workspace B inbox missing own token {token}");
            assert!(!in_a, "workspace A inbox leaked workspace B token {token}");
        }
    }
    hermetic.assert_real_registry_unchanged(real_registry);
}

fn current_receiver(workspace: &Path) -> Value {
    let state = team_agent::state::persist::load_runtime_state(workspace).unwrap();
    state["teams"]["current"]["leader_receiver"].clone()
}

/// Rendezvous only: the real server supplies the inventory, serializes both
/// conditional writes and supplies the winning nonce to the losing client.
fn rendezvous_tmux_bin(root: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let bin = root.join("rendezvous");
    std::fs::create_dir(&bin).unwrap();
    std::os::unix::fs::symlink(hermetic::fixture_tmux_binary(), bin.join("real-tmux")).unwrap();
    let tmux = bin.join("tmux");
    std::fs::write(&tmux, r##"#!/bin/sh
real="$OBSERVER_ROOT/rendezvous/real-tmux"
if [ "$1" != "-S" ] || [ "$2" != "$OBSERVER_SOCKET" ]; then exec "$real" "$@"; fi
log="$OBSERVER_ROOT/set-option.log"
barrier() {
    mkdir -p "$1"
    : > "$1/$OBSERVER_ID"
    n=0
    while [ ! -f "$1/a" ] || [ ! -f "$1/b" ]; do
        n=$((n+1))
        [ "$n" -lt 300 ] || exit 42
        sleep 0.05
    done
}
case " $* " in
  *" list-panes "*)
    if [ ! -f "$OBSERVER_ROOT/empty-observers/$OBSERVER_ID" ]; then
        "$real" "$@" || exit 1
        nonce=$("$real" -S "$OBSERVER_SOCKET" show-options -pqv -t "$OBSERVER_PANE" @team_agent_pane_binding_nonce)
        [ -z "$nonce" ] || exit 42
        barrier "$OBSERVER_ROOT/empty-observers"
        exit 0
    fi
    ;;
  *" set-option "*" @team_agent_pane_binding_nonce "*)
    case " $* " in *" -o "*) opt=1 ;; *) opt=0 ;; esac
    printf 'id=%s o=%s attempt\n' "$OBSERVER_ID" "$opt" >> "$log"
    barrier "$OBSERVER_ROOT/set-option-arrivals"
    err="$OBSERVER_ROOT/write-$OBSERVER_ID.err"
    "$real" "$@" 2> "$err"
    rc=$?
    if [ "$rc" -eq 0 ]; then
        printf 'wrote id=%s\n' "$OBSERVER_ID" >> "$log"
    elif grep -q 'already set' "$err"; then
        printf 'already_set id=%s\n' "$OBSERVER_ID" >> "$log"
    fi
    cat "$err" >&2
    exit "$rc"
    ;;
esac
exec "$real" "$@"
"##).unwrap();
    std::fs::set_permissions(tmux, std::fs::Permissions::from_mode(0o755)).unwrap();
    bin
}

fn assert_single_registry_source(hermetic: &HermeticTestEnv, source: &str) {
    let entries = hermetic.registry_entries();
    assert_eq!(
        entries.len(),
        1,
        "expected exactly one registry entry under hermetic HOME; entries={entries:?}"
    );
    assert_eq!(
        entries[0].1.get("source").and_then(Value::as_str),
        Some(source),
        "expected hermetic registry entry source={source}; entry={}",
        entries[0].1
    );
}

fn cli_success_failure(output: &Output, label: &str) -> Option<String> {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let value = match serde_json::from_slice::<Value>(&output.stdout) {
        Ok(value) => value,
        Err(_) => {
            return Some(format!(
                "{label}: stdout must be JSON; code={:?} stdout={stdout:?} stderr={stderr:?}",
                output.status.code()
            ));
        }
    };
    if output.status.code() != Some(0) {
        return Some(format!(
            "{label}: expected exit 0; stdout={stdout:?} stderr={stderr:?}"
        ));
    }
    if value["ok"] != json!(true) {
        return Some(format!("{label}: expected ok=true, got {value}"));
    }
    if !matches!(
        value["status"].as_str(),
        Some("claimed") | Some("already_bound")
    ) {
        return Some(format!(
            "{label}: status must be claimed/already_bound, got {value}"
        ));
    }
    if value["reason"] == json!("caller_not_leader_shaped") {
        return Some(format!(
            "{label}: explicit recovery must not inspect leader-shaped command metadata; got {value}"
        ));
    }
    None
}

fn seed_runtime_state(ws: &Path) {
    team_agent::state::persist::save_runtime_state(
        ws,
        &json!({
            "active_team_key": "current",
            "session_name": "current",
            "team_dir": ws.to_string_lossy().to_string(),
            "agents": {},
            "teams": {
                "current": {
                    "session_name": "current",
                    "team_dir": ws.to_string_lossy().to_string(),
                    "agents": {}
                }
            }
        }),
    )
    .unwrap();
}

fn seed_comms_runtime_state(
    ws: &Path,
    session_name: &str,
    endpoint: &Path,
    worker: &HermeticTestEnv,
) {
    let endpoint = endpoint.to_string_lossy();
    let pane = fixture_pane(worker);
    let agents = json!({"worker_a": {
        "agent_id": "worker_a", "owner_team_id": "current", "provider": "fake",
        "status": "running", "session_name": pane.session, "tmux_endpoint": pane.socket,
        "pane_id": pane.pane, "pane_pid": pane.pid,
        "pane_birth_identity": team_agent_contract::host::process::process_birth_identity(pane.pid).unwrap()
    }});
    team_agent::state::persist::save_runtime_state(
        ws,
        &json!({
            "active_team_key": "current",
            "team_key": "current",
            "session_name": session_name,
            "team_dir": ws.to_string_lossy(),
            "tmux_endpoint": endpoint,
            "tmux_socket": endpoint,
            "transport": { "kind": "tmux" },
            "agents": agents,
            "teams": {
                "current": {
                    "team_key": "current",
                    "session_name": session_name,
                    "team_dir": ws.to_string_lossy(),
                    "tmux_endpoint": endpoint,
                    "tmux_socket": endpoint,
                    "agents": agents,
                    "tasks": [
                        { "id": "task_comms", "assignee": "worker_a", "status": "pending" }
                    ]
                }
            },
            "tasks": [
                { "id": "task_comms", "assignee": "worker_a", "status": "pending" }
            ]
        }),
    )
    .unwrap();
}

fn claim_current(hermetic: &HermeticTestEnv, workspace: &Path, env: &[(&str, &str)]) -> Output {
    hermetic.run_cli_env(
        workspace,
        &[
            "claim-leader",
            "--workspace",
            workspace.to_str().unwrap(),
            "--team",
            "current",
            "--confirm",
            "--json",
        ],
        env,
    )
}

fn receiver_nonce(workspace: &Path) -> String {
    current_receiver(workspace)["binding_nonce"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

struct SharedLeaderPane {
    session: String,
    socket: PathBuf,
    pane: String,
    pid: u32,
}

fn fixture_pane(env: &HermeticTestEnv) -> SharedLeaderPane {
    let mut query = Command::new(hermetic::fixture_tmux_binary());
    env.configure_command(&mut query);
    let out = query
        .args([
            "display-message",
            "-p",
            "#{socket_path}\t#{session_name}\t#{pane_id}\t#{pane_pid}\t#{pane_current_path}",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let info = String::from_utf8(out.stdout).unwrap();
    let mut fields = info.trim().split('\t');
    let socket = PathBuf::from(fields.next().unwrap());
    let session = fields.next().unwrap().to_owned();
    let pane = fields.next().unwrap().to_owned();
    let pid = fields.next().unwrap().parse().unwrap();
    assert_eq!(Path::new(fields.next().unwrap()), env.root());
    assert!(pane.starts_with('%'));
    SharedLeaderPane {
        session,
        socket,
        pane,
        pid,
    }
}

struct WorkerMcp {
    child: Child,
    stdin: ChildStdin,
    stdout_rx: Receiver<String>,
    next_id: i64,
}

impl WorkerMcp {
    fn call_tool(&mut self, name: &str, arguments: Value) -> Value {
        let raw = self.rpc("tools/call", json!({"name": name, "arguments": arguments}));
        let result = raw
            .get("result")
            .unwrap_or_else(|| panic!("tools/call {name} missing result: {raw}"));
        let is_error = result
            .get("isError")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let text = result
            .get("content")
            .and_then(Value::as_array)
            .and_then(|item| item.first())
            .and_then(|item| item.get("text"))
            .and_then(Value::as_str)
            .unwrap_or("{}");
        let body = serde_json::from_str(text).unwrap_or_else(|_| json!({"raw_text": text}));
        assert!(
            !is_error,
            "MCP tools/call {name} returned isError; body={body} raw={raw}"
        );
        assert_ne!(
            body.get("ok").and_then(Value::as_bool),
            Some(false),
            "MCP tools/call {name} body ok=false; body={body} raw={raw}"
        );
        body
    }

    fn rpc(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let request = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        });
        writeln!(self.stdin, "{request}").expect("write json-rpc request");
        self.stdin.flush().expect("flush json-rpc request");
        let line = self
            .stdout_rx
            .recv_timeout(Duration::from_secs(75))
            .unwrap_or_else(|_| panic!("timed out waiting for MCP {method}"));
        let value: Value = serde_json::from_str(&line)
            .unwrap_or_else(|error| panic!("invalid JSON-RPC for {method}: {error}; line={line}"));
        assert!(
            value.get("error").is_none(),
            "JSON-RPC {method} protocol error: {value}"
        );
        value
    }
}

impl Drop for WorkerMcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn spawn_worker_mcp(hermetic: &HermeticTestEnv, candidate: &Path, workspace: &Path) -> WorkerMcp {
    let mut command = Command::new(candidate);
    command
        .args(["mcp-server", "--workspace", workspace.to_str().unwrap()])
        .current_dir(workspace);
    hermetic.configure_command(&mut command);
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    let mut child = command.spawn().expect("spawn candidate mcp-server");
    let stdin = child.stdin.take().expect("mcp stdin");
    let stdout = child.stdout.take().expect("mcp stdout");
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let mut client = WorkerMcp {
        child,
        stdin,
        stdout_rx: rx,
        next_id: 1,
    };
    let init = client.rpc("initialize", json!({"protocolVersion": "2024-11-05"}));
    assert_eq!(
        init["result"]["serverInfo"]["name"],
        json!("team_orchestrator"),
        "mcp-server initialize identity; init={init}"
    );
    client
}

fn mcp_round(mcp_a: &mut WorkerMcp, mcp_b: &mut WorkerMcp, tokens: &[String; 4]) {
    log_mcp_response(
        "A",
        "send_message",
        mcp_a.call_tool(
            "send_message",
            json!({"to": "leader", "content": tokens[0]}),
        ),
    );
    log_mcp_response(
        "A",
        "report_result",
        mcp_a.call_tool(
            "report_result",
            json!({
                "task_id": "task_comms",
                "agent_id": "worker_a",
                "status": "success",
                "summary": tokens[1]
            }),
        ),
    );
    log_mcp_response(
        "B",
        "send_message",
        mcp_b.call_tool(
            "send_message",
            json!({"to": "leader", "content": tokens[2]}),
        ),
    );
    log_mcp_response(
        "B",
        "report_result",
        mcp_b.call_tool(
            "report_result",
            json!({
                "task_id": "task_comms",
                "agent_id": "worker_a",
                "status": "success",
                "summary": tokens[3]
            }),
        ),
    );
}

fn log_mcp_response(team: &str, tool: &str, body: Value) {
    eprintln!(
        "{}",
        json!({
            "comms_mcp": {
                "team": team,
                "tool": tool,
                "ok": body.get("ok"),
                "status": body.get("status"),
                "reason": body.get("reason"),
                "channel": body.get("channel"),
                "message_id": body.get("message_id"),
                "leader_notified": body.get("leader_notified"),
                "notification_status": body.get("notification_status"),
                "notification_channel": body.get("notification_channel"),
                "notification_message_id": body.get("notification_message_id"),
                "result_id": body.get("result_id"),
                "warning": body.get("warning"),
            }
        })
    );
}

fn wait_for_pane_tokens(socket: &Path, pane: &str, tokens: &[String]) -> Result<String, String> {
    let socket_str = socket.to_str().expect("tmux socket utf8");
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut last = String::new();
    while Instant::now() < deadline {
        last = capture_fixture_pane(socket_str, pane);
        if tokens.iter().all(|token| last.contains(token)) {
            return Ok(last);
        }
        thread::sleep(Duration::from_millis(250));
    }
    Err(last)
}

fn capture_fixture_pane(socket: &str, pane: &str) -> String {
    let output = Command::new("tmux")
        .args([
            "-S",
            socket,
            "capture-pane",
            "-p",
            "-J", // Join terminal soft wraps before matching canary tokens.
            "-S",
            "-2000",
            "-t",
            pane,
        ])
        .output()
        .expect("tmux capture-pane");
    assert!(
        output.status.success(),
        "tmux capture-pane failed: socket={socket} pane={pane} stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn inbox_contains_token(workspace: &Path, token: &str) -> bool {
    let inbox = team_agent::inbox_store::read(workspace, "leader", 64, Some("current"))
        .expect("read scoped append-only leader inbox");
    inbox["messages"]
        .as_array()
        .expect("inbox messages")
        .iter()
        .any(|record| {
            assert_eq!(record["team"], "current");
            assert_eq!(record["recipient"], "leader");
            assert_eq!(record["sender"], "worker_a");
            record["content"]
                .as_str()
                .is_some_and(|content| content.contains(token))
        })
}

fn assert_canonical_current_team_receiver(workspace: &Path, label: &str) {
    let state = team_agent::state::persist::load_runtime_state(workspace).unwrap();
    let team_keys = state
        .get("teams")
        .and_then(Value::as_object)
        .map(|teams| teams.keys().cloned().collect::<Vec<_>>())
        .unwrap_or_default();
    assert_eq!(
        team_keys,
        vec!["current".to_string()],
        "{label}: claim must leave only teams.current; keys={team_keys:?}"
    );
    assert_eq!(
        state.get("team_key").and_then(Value::as_str),
        Some("current"),
        "{label}: root team_key must stay current; state_keys={}",
        state
            .as_object()
            .map(|object| object.keys().cloned().collect::<Vec<_>>().join(","))
            .unwrap_or_default()
    );
    assert_eq!(
        state.get("active_team_key").and_then(Value::as_str),
        Some("current"),
        "{label}: active_team_key must stay current"
    );
    assert_eq!(
        state["teams"]["current"]
            .get("team_key")
            .and_then(Value::as_str),
        Some("current"),
        "{label}: teams.current.team_key must stay current"
    );
    let receiver = &state["teams"]["current"]["leader_receiver"];
    assert_eq!(
        receiver.get("status").and_then(Value::as_str),
        Some("attached"),
        "{label}: receiver must land on teams.current"
    );
    assert!(
        receiver
            .get("pane_id")
            .and_then(Value::as_str)
            .is_some_and(|pane| pane.starts_with('%')),
        "{label}: current receiver must have a pane id"
    );
    assert!(
        state
            .get("leader_receiver")
            .is_none_or(|value| value.is_null()),
        "{label}: must not patch top-level leader_receiver; product projection must read teams.current"
    );
}

fn dump_comms_refusal(
    stage: &str,
    workspace_a: &Path,
    workspace_b: &Path,
    fixture: &SharedLeaderPane,
    tokens: &[String],
    capture: &str,
) {
    eprintln!(
        "{}",
        json!({
            "comms_fail": {
                "stage": stage,
                "missing_tokens": tokens.iter().filter(|token| !capture.contains(token.as_str())).cloned().collect::<Vec<_>>(),
                "capture_has_fallback": capture.contains("delivered_via=fallback_pane"),
                "A": workspace_refusal(workspace_a, fixture),
                "B": workspace_refusal(workspace_b, fixture),
            }
        })
    );
}

fn workspace_refusal(workspace: &Path, fixture: &SharedLeaderPane) -> Value {
    let state = team_agent::state::persist::load_runtime_state(workspace).unwrap_or(json!({}));
    let receiver = state
        .get("teams")
        .and_then(|teams| teams.get("current"))
        .and_then(|team| team.get("leader_receiver"))
        .cloned()
        .unwrap_or(json!({}));
    let binding = receiver
        .get("binding_nonce")
        .and_then(Value::as_str)
        .unwrap_or("");
    let live = fixture_live_nonce(&fixture.socket, &fixture.pane);
    json!({
        "team_key": state.get("team_key"),
        "active_team_key": state.get("active_team_key"),
        "team_map_keys": state.get("teams").and_then(Value::as_object).map(|teams| teams.keys().cloned().collect::<Vec<_>>()),
        "top_receiver_present": state.get("leader_receiver").is_some_and(|value| !value.is_null()),
        "current_receiver_status": receiver.get("status"),
        "binding_matches_live_nonce": match (binding.is_empty(), live) {
            (false, Some(live)) => Some(binding == live),
            _ => None,
        },
        "messages": message_refusal_rows(workspace),
        "blocked": blocked_delivery_events(workspace),
    })
}

fn message_refusal_rows(workspace: &Path) -> Value {
    let db = workspace.join(".team/runtime/team.db");
    if !db.exists() {
        return json!([]);
    }
    let Ok(conn) = rusqlite::Connection::open(&db) else {
        return json!([]);
    };
    let mut rows = Vec::new();
    if let Ok(mut stmt) = conn.prepare(
        "select message_id, status, error, owner_team_id, recipient from messages order by created_at",
    ) {
        if let Ok(iter) = stmt.query_map([], |row| {
            Ok(json!({
                "message_id": row.get::<_, String>(0)?,
                "status": row.get::<_, String>(1)?,
                "error": row.get::<_, Option<String>>(2)?,
                "owner_team_id": row.get::<_, Option<String>>(3)?,
                "recipient": row.get::<_, String>(4)?,
            }))
        }) {
            for row in iter.flatten() {
                rows.push(row);
            }
        }
    }
    json!(rows)
}

fn blocked_delivery_events(workspace: &Path) -> Value {
    let path = workspace.join(".team/logs/events.jsonl");
    let Ok(text) = std::fs::read_to_string(&path) else {
        return json!([]);
    };
    let mut events = Vec::new();
    for line in text.lines() {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let event = value.get("event").and_then(Value::as_str).unwrap_or("");
        if event != "leader_receiver.delivery_blocked"
            && event != "leader_receiver.fallback_pane_attempt"
            && event != "mcp.report_result"
        {
            continue;
        }
        events.push(json!({
            "event": event,
            "message_id": value.get("message_id"),
            "channel_reason": value.get("channel_reason"),
            "channel": value.get("channel"),
            "status": value.get("status"),
            "notification_status": value.get("notification_status"),
            "notification_channel": value.get("notification_channel"),
        }));
    }
    json!(events)
}

fn fixture_live_nonce(socket: &Path, pane: &str) -> Option<String> {
    let output = Command::new("tmux")
        .args([
            "-S",
            socket.to_str()?,
            "show-options",
            "-p",
            "-v",
            "-t",
            pane,
            "@team_agent_pane_binding_nonce",
        ])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let nonce = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if nonce.is_empty() {
        None
    } else {
        Some(nonce)
    }
}
