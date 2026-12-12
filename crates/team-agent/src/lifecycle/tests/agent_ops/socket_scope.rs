use super::lanea_team_ws;
use crate::lifecycle::tests::launch_spawn::{quick_start_team_dir, seed_healthy_coordinator, QS_VALID_ROLE};
use crate::lifecycle::tests::{aid, sess, temp_ws};
use crate::lifecycle::{reset_agent, stop_agent, ResetAgentOutcome};
use serde_json::{json, Value};

#[derive(Clone)]
struct SocketRecordingRunner {
    recorded: std::sync::Arc<std::sync::Mutex<Vec<Vec<String>>>>,
}

impl crate::tmux_backend::CommandRunner for SocketRecordingRunner {
    fn run(&self, argv: &[String]) -> Result<crate::tmux_backend::CommandOutput, std::io::Error> {
        self.recorded.lock().unwrap().push(argv.to_vec());
        Ok(crate::tmux_backend::CommandOutput {
            success: true,
            code: Some(0),
            stdout: String::new(),
            stderr: String::new(),
        })
    }
}

fn socket_for_workspace(workspace: &std::path::Path) -> String {
    use crate::transport::Transport as _;
    let recorded = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let runner = SocketRecordingRunner {
        recorded: std::sync::Arc::clone(&recorded),
    };
    let backend =
        crate::tmux_backend::TmuxBackend::with_runner_for_workspace(Box::new(runner), workspace);
    backend.has_session(&sess("team-implteam")).unwrap();
    let socket = recorded.lock().unwrap()[0][2].clone();
    socket
}

// BUG A / CP-1: public lifecycle handlers such as stop_agent receive either the run workspace or
// the team dir, but the daemon is bound to the run workspace socket. A team-dir raw for_workspace
// derives a different -L socket and makes stop_agent silently see no windows.
#[test]
fn bug_a_team_dir_lifecycle_socket_matches_daemon_run_workspace_socket() {
    let run_ws = temp_ws();
    std::fs::create_dir_all(crate::model::paths::runtime_dir(&run_ws)).unwrap();
    let team_dir = run_ws.join("agents");
    std::fs::create_dir_all(&team_dir).unwrap();

    let daemon_socket = socket_for_workspace(&run_ws);
    let lifecycle_ws = crate::model::paths::canonical_run_workspace(&team_dir).unwrap();
    let stop_socket = socket_for_workspace(&lifecycle_ws);
    assert_eq!(
        stop_socket, daemon_socket,
        "team-dir lifecycle ops must derive the same -L socket as the daemon run workspace"
    );
    assert_ne!(
        socket_for_workspace(&team_dir),
        daemon_socket,
        "regression guard: raw team_dir for_workspace is the buggy socket"
    );
}

#[test]
#[ignore = "real-machine: stop_agent with a team-dir input kills an existing worker window on the daemon -L socket"]
fn bug_a_stop_agent_team_dir_input_kills_existing_window_real_machine() {
    let team_dir = quick_start_team_dir(QS_VALID_ROLE);
    let report = stop_agent(&team_dir, &aid("w1"), None).expect("real stop-agent");
    assert!(
        report.stopped,
        "existing worker window must be killed, not silently reported absent"
    );
}

struct EnvVarGuard {
    key: &'static str,
    previous: Option<String>,
}

impl EnvVarGuard {
    fn set(key: &'static str, value: &str) -> Self {
        let previous = std::env::var(key).ok();
        unsafe {
            std::env::set_var(key, value);
        }
        Self { key, previous }
    }
}

impl Drop for EnvVarGuard {
    fn drop(&mut self) {
        unsafe {
            if let Some(value) = self.previous.take() {
                std::env::set_var(self.key, value);
            } else {
                std::env::remove_var(self.key);
            }
        }
    }
}

#[cfg(unix)]
struct TmuxShim {
    log: std::path::PathBuf,
    _path: EnvVarGuard,
    _log: EnvVarGuard,
    _endpoint: EnvVarGuard,
    _session: EnvVarGuard,
    _pane: EnvVarGuard,
    _real_tmux: EnvVarGuard,
}

#[cfg(unix)]
fn install_e27_tmux_shim(expected_endpoint: &str, session_name: &str) -> TmuxShim {
    use std::os::unix::fs::PermissionsExt;

    let root = temp_ws().join("e27_tmux_shim");
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let log = root.join("tmux-argv.log");
    let tmux = bin.join("tmux");
    let real_tmux = std::process::Command::new("sh")
        .arg("-lc")
        .arg("command -v tmux || true")
        .output()
        .ok()
        .and_then(|out| String::from_utf8(out.stdout).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_default();
    std::fs::write(
        &tmux,
        r#"#!/bin/sh
set -eu
log="${TEAM_AGENT_E27_TMUX_LOG}"
expected="${TEAM_AGENT_E27_EXPECTED_ENDPOINT}"
session="${TEAM_AGENT_E27_SESSION_NAME}"
pane="${TEAM_AGENT_E27_PANE_ID}"
killed_marker="${log}.killed"
spawned_marker="${log}.spawned"
anchor_marker="${log}.anchor"
track=0
case "$*" in
  *"$expected"*|*"$session"*|*"$pane"*) track=1 ;;
esac
if [ "$track" != 1 ]; then
  if [ -n "${TEAM_AGENT_E27_REAL_TMUX}" ]; then
    exec "${TEAM_AGENT_E27_REAL_TMUX}" "$@"
  fi
  exit 127
fi
# 0.5.39 Slice 2: worker spawn now goes through the worker shell
# wrapper (tmux-server-death-locate §7 Slice 2), which embeds a
# printf format literal containing "\n" bytes so the pane retains an
# inert sh tail with an explicit exit marker instead of collapsing to
# `[exited]`. Those embedded newlines land inside the
# tmux argv payload, so a naive `printf '%s\n' "$*"` writes multiple
# lines per tmux invocation and downstream `raw.lines()` scans see
# fake "argv" lines that carry only the marker text. Escape newlines
# to a literal `\n` marker so one shim call = one log line = one
# assertion target.
printf '%s\n' "$*" | awk 'BEGIN{ORS=""} {print sep $0; sep="\\n"} END{print "\n"}' >> "$log"
case "$*" in
  *"-S $expected"*) ;;
  *)
    echo "missing expected socket $expected: $*" >&2
    exit 18
    ;;
esac
# 0.4.10+ reset-gate fix: track kill-pane so the next display-message
# probe reports the pane as gone. The reset hard gate calls has_pane
# after stop_agent_at_paths returns; a shim that always reports the
# original pane as live would trip the gate.
case "$*" in
  *"kill-pane -t $pane"*)
    : > "$killed_marker"
    exit 0
    ;;
esac
case "$*" in
  *"list-panes -s -t =$session: -F"*)
    if [ -f "$anchor_marker" ]; then
      printf '%%9299\t[team-agent keepalive]\n'
    fi
    if [ ! -f "$killed_marker" ]; then
      printf '%s\talpha\n' "$pane"
    fi
    if [ -f "$spawned_marker" ]; then
      printf '%%9288\talpha\n'
    fi
    exit 0
    ;;
  *"new-window "*"[team-agent keepalive]"*)
    : > "$anchor_marker"
    printf '%%9299\n'
    exit 0
    ;;
  *"new-window "*|*"new-session "*)
    : > "$spawned_marker"
    printf '%%9288\n'
    exit 0
    ;;
  *"display-message -p -t $pane #{pane_id}"*)
    if [ -f "$killed_marker" ]; then
      echo "can't find pane: $pane" >&2
      exit 1
    fi
    printf '%s\n' "$pane"
    exit 0
    ;;
  # Like tmux, a live pane answers the probe with its own id.
  *"display-message -p -t %9288 #{pane_id}"*)
    if [ -f "$spawned_marker" ]; then
      printf '%%9288\n'
      exit 0
    fi
    echo "can't find pane: %9288" >&2
    exit 1
    ;;
  *"list-windows -t =$session: -F #{window_name}"*)
    exit 0
    ;;
  *"list-panes -a -F"*)
    if [ -f "$spawned_marker" ]; then
      printf '%%9288\t%s\t0\talpha\t0\t/dev/ttys099\tnode\t1\t/tmp\t1\t0\t9288\n' "$session"
      exit 0
    fi
    # Hard-gate post-stop snapshot: no residual same-role panes after kill.
    if [ -f "$killed_marker" ]; then
      exit 0
    fi
    exit 0
    ;;
  *"has-session -t =$session:"*)
    exit 0
    ;;
  *)
    exit 0
    ;;
esac
"#,
    )
    .unwrap();
    let mut perms = std::fs::metadata(&tmux).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&tmux, perms).unwrap();
    let old_path = std::env::var("PATH").unwrap_or_default();
    TmuxShim {
        log: log.clone(),
        _path: EnvVarGuard::set("PATH", &format!("{}:{old_path}", bin.display())),
        _log: EnvVarGuard::set("TEAM_AGENT_E27_TMUX_LOG", &log.to_string_lossy()),
        _endpoint: EnvVarGuard::set("TEAM_AGENT_E27_EXPECTED_ENDPOINT", expected_endpoint),
        _session: EnvVarGuard::set("TEAM_AGENT_E27_SESSION_NAME", session_name),
        _pane: EnvVarGuard::set("TEAM_AGENT_E27_PANE_ID", "%9277"),
        _real_tmux: EnvVarGuard::set("TEAM_AGENT_E27_REAL_TMUX", &real_tmux),
    }
}

fn seed_e27_attached_socket_state(ws: &std::path::Path, endpoint: &str, session_name: &str) {
    let mut state = crate::state::persist::load_runtime_state(ws).unwrap();
    let obj = state.as_object_mut().unwrap();
    obj.insert("session_name".to_string(), json!(session_name));
    obj.insert("tmux_endpoint".to_string(), json!(endpoint));
    obj.insert("tmux_socket".to_string(), json!(endpoint));
    let alpha = obj
        .get_mut("agents")
        .and_then(serde_json::Value::as_object_mut)
        .and_then(|agents| agents.get_mut("alpha"))
        .and_then(serde_json::Value::as_object_mut)
        .unwrap();
    alpha.insert("status".to_string(), json!("running"));
    alpha.insert("provider".to_string(), json!("fake"));
    alpha.insert("window".to_string(), json!("alpha"));
    alpha.insert("pane_id".to_string(), json!("%9277"));
    alpha.insert("session_id".to_string(), json!("old-session"));
    crate::state::persist::save_runtime_state(ws, &state).unwrap();
    seed_healthy_coordinator(ws);
}

fn assert_only_expected_socket_used(log: &std::path::Path, expected_endpoint: &str) {
    let raw = std::fs::read_to_string(log).unwrap();
    assert!(!raw.is_empty(), "tmux shim was not invoked");
    assert!(
        !raw.contains("-L ta-"),
        "lifecycle worker operation must not use workspace-derived -L ta-* socket; argv log:\n{raw}"
    );
    for line in raw.lines() {
        assert!(
            line.contains(&format!("-S {expected_endpoint}")),
            "tmux argv must use state endpoint {expected_endpoint}; got line {line:?}; full log:\n{raw}"
        );
    }
}

// 0.5.x Windows portability Batch 5: E27 tests use a shell-script
// tmux shim + Unix socket paths. Unix-only.
#[cfg(unix)]
#[test]
#[serial_test::serial(env)]
fn e27_stop_agent_uses_attached_explicit_state_socket() {
    let endpoint = "/tmp/loop13-e27-explicit.sock";
    let session_name = "team-e27-explicit-stop";
    let ws = lanea_team_ws("running");
    seed_e27_attached_socket_state(&ws, endpoint, session_name);
    let shim = install_e27_tmux_shim(endpoint, session_name);

    let report = stop_agent(&ws, &aid("alpha"), None).expect("stop-agent");

    assert!(
        report.stopped,
        "attached explicit-socket worker should be stopped"
    );
    assert_only_expected_socket_used(&shim.log, endpoint);
    let raw = std::fs::read_to_string(&shim.log).unwrap();
    assert!(raw.contains(&format!("list-panes -s -t ={session_name}:")));
    assert!(raw.contains("set-window-option -t %9299 remain-on-exit on"));
    assert!(raw.contains("respawn-pane -k -t %9299 exit 0"));
    let state = crate::state::persist::load_runtime_state(&ws).unwrap();
    assert_eq!(
        state
            .pointer("/agents/alpha/status")
            .and_then(serde_json::Value::as_str),
        Some("stopped")
    );
}

#[cfg(unix)]
#[test]
#[serial_test::serial(env)]
fn e27_reset_agent_uses_attached_explicit_state_socket_for_stop_and_spawn() {
    let endpoint = "/tmp/loop13-e27-explicit.sock";
    let session_name = "team-e27-explicit-reset";
    let ws = lanea_team_ws("running");
    seed_e27_attached_socket_state(&ws, endpoint, session_name);
    let shim = install_e27_tmux_shim(endpoint, session_name);

    let outcome = reset_agent(&ws, &aid("alpha"), true, false, None).expect("reset-agent");

    assert!(
        matches!(outcome, ResetAgentOutcome::Reset { .. }),
        "reset-agent should complete over attached explicit socket; got {outcome:?}"
    );
    assert_only_expected_socket_used(&shim.log, endpoint);
    let raw = std::fs::read_to_string(&shim.log).unwrap();
    assert!(
        raw.contains("kill-pane"),
        "reset must stop the old pane first; argv log:\n{raw}"
    );
    assert!(
        raw.contains("new-window") || raw.contains("new-session"),
        "reset must respawn the worker through the same endpoint; argv log:\n{raw}"
    );
    let state = crate::state::persist::load_runtime_state(&ws).unwrap();
    assert_ne!(
        state
            .pointer("/agents/alpha/session_id")
            .and_then(serde_json::Value::as_str),
        Some("old-session"),
        "discard-session must not preserve the old session id"
    );
}

#[cfg(unix)]
#[test]
#[serial_test::serial(env)]
fn e27_stop_agent_expands_short_state_socket_name() {
    let short = "ta-loop13-e27-short";
    let session_name = "team-e27-short-stop";
    let expected = crate::tmux_backend::socket_path_for_name(short)
        .unwrap()
        .to_string_lossy()
        .to_string();
    let ws = lanea_team_ws("running");
    seed_e27_attached_socket_state(&ws, short, session_name);
    let shim = install_e27_tmux_shim(&expected, session_name);

    let report = stop_agent(&ws, &aid("alpha"), None).expect("stop-agent short endpoint");

    assert!(report.stopped, "short endpoint worker should be stopped");
    assert_only_expected_socket_used(&shim.log, &expected);
}
