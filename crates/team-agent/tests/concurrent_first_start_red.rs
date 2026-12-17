//! Concurrent first starts of a team that does not exist yet.
//!
//! Contract (the first teammate started where no team exists creates the team):
//! - concurrent starts into a team that does not exist yet create it exactly once. One start
//!   creates it; every other start waits for that creation to end, finds the team and continues
//!   as a seat start. So when every request is valid, every start answers ok with its seat running
//!   in the one new team, and none is refused or fails because another start was creating it;
//! - a creation that fails leaves nothing behind: no team, no seat rows, no runtime spec, and the
//!   active team stays where it was;
//! - a start never removes a spec, state entry or file that another start wrote.
//!
//! Black-box: the real CLI binary, real tmux on the fixture's own socket root, fake-worker panes,
//! an isolated HOME. To make the overlap certain rather than likely, the starts are released
//! together from a barrier, and a `tmux` shim in front of the real one takes one second to open
//! the new team's session (and, for the failure cases, then refuses it). For the failed-creation
//! case the shim also orders two starts: the first is held at its check for an existing session
//! of the new team (bounded, so a start that waits for the creation never deadlocks on it) until
//! the second one opens that session, and the first one's session is refused last. Nothing else
//! changes.
//!
//! The cases run one at a time, and the shim hands tmux only stdin, stdout and stderr. On macOS a
//! child spawned by one thread can inherit a pipe another thread has just opened, before that
//! pipe is marked close-on-exec. A start that inherited another start's output pipe would pass it
//! to the tmux server it creates, which keeps every inherited descriptor for its whole life, so
//! the other start's output would not end until the server is reaped.
//!
//! `r_*` cases are RED on the baseline; `g_*` cases are guards that stay green.
#![cfg(unix)]
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

#[path = "e2e/framework.rs"]
pub mod framework;
use framework::hermetic_guard as hermetic;

use framework::{run_ta_env, tmux_windows_on_socket, wait_for, TaResult, TestWorkspace};
use serde_json::Value;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Barrier, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use team_agent::model::yaml::{self, Value as Yaml};

const NEW_TEAM: &str = "crew";
const SEATS: usize = 6;
const READY: Duration = Duration::from_secs(60);
const POLL: Duration = Duration::from_millis(200);
/// A start still running after this long is reported with a process snapshot: the fixture's
/// private tmux root is reaped at 110 s, so a late assertion would otherwise only see its loss.
const SLOW_START: Duration = Duration::from_secs(30);
/// Receipt texts the contract rules out when every request is valid.
const RACE_FAILURES: [&str; 3] =
    ["state persistence failed", "spec compile failed", "team context appeared during bootstrap"];

/// How the shim treats the new team's tmux session.
#[derive(Clone, Copy, PartialEq)]
enum NewTeamSession {
    Slow,
    SlowThenRefused,
    /// Refused, with the first start held at its existing-session check until another start
    /// opens the session (at most 5 s); the held start's session is refused after 3 s, the
    /// others after 1 s.
    OrderedThenRefused,
}

struct Lab {
    ws: TestWorkspace,
    path: String,
    log: PathBuf,
    held: PathBuf,
    /// Slow starts and the processes seen while they were still running.
    stalls: Mutex<Vec<String>>,
    /// Held until the workspace above has been cleaned up: no other case spawns meanwhile.
    _serial: MutexGuard<'static, ()>,
}

static SERIAL: Mutex<()> = Mutex::new(());

impl Lab {
    fn new(tag: &str) -> Self {
        let serial = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let ws = TestWorkspace::new(tag).with_owned_caller();
        let bin = ws.caller.as_ref().unwrap().root().join(format!("{tag}-bin"));
        fs::create_dir_all(&bin).unwrap();
        let log = bin.join("new-team-sessions.log");
        let held = bin.join("held");
        let opened = bin.join("opened");
        let shim = bin.join("tmux");
        fs::write(
            &shim,
            format!(
                r#"#!/bin/sh
case " $* " in
  *" has-session "*-{NEW_TEAM}*)
    if [ "${{NEW_TEAM_SESSION:-}}" = ordered ] && mkdir '{held}' 2>/dev/null; then
      echo "$PPID" > '{held}/pid'
      i=0; while [ ! -d '{opened}' ] && [ $i -lt 50 ]; do sleep 0.1; i=$((i+1)); done
    fi ;;
  *" new-session "*-{NEW_TEAM}*)
    printf '%s\n' "$*" >> '{log}'
    mkdir '{opened}' 2>/dev/null
    if [ "$PPID" = "$(cat '{held}/pid' 2>/dev/null)" ]; then sleep 3; else sleep 1; fi
    if [ "${{NEW_TEAM_SESSION:-slow}}" != slow ]; then echo 'new team session refused by the test tmux' >&2; exit 1; fi ;;
esac
if [ -n "${{BASH_VERSION:-}}${{ZSH_VERSION:-}}" ]; then
  for fd in /dev/fd/*; do fd=${{fd##*/}}; [ "$fd" -gt 2 ] && eval "exec $fd>&-"; done
fi
exec '{real}' "$@"
"#,
                log = log.display(),
                held = held.display(),
                opened = opened.display(),
                real = hermetic::fixture_tmux_binary().display(),
            ),
        )
        .unwrap();
        fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).unwrap();
        let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default());
        let lab = Self { ws, path, log, held, stalls: Mutex::new(Vec::new()), _serial: serial };
        lab.wait_for_fixture_leader();
        lab
    }

    /// The fixture leader's pane must show its command before a start binds it as the leader;
    /// under load its process can still be starting when the first start runs.
    fn wait_for_fixture_leader(&self) {
        let mut probe = Command::new("true");
        self.ws.caller.as_ref().unwrap().configure_command(&mut probe);
        let env = |key: &str| {
            probe.get_envs().find(|(name, _)| *name == key).and_then(|(_, value)| value)
                .and_then(|value| value.to_str()).map(str::to_owned).unwrap_or_default()
        };
        let socket = env("TMUX").split(',').next().unwrap_or_default().to_owned();
        let pane = env("TMUX_PANE");
        let command = || {
            Command::new(hermetic::fixture_tmux_binary())
                .args(["-S", &socket, "display-message", "-p", "-t", &pane, "#{pane_current_command}"])
                .stdin(Stdio::null())
                .output()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
                .unwrap_or_default()
        };
        assert!(
            wait_for(
                || command().to_ascii_lowercase().starts_with("python"),
                READY,
                POLL
            ),
            "fixture leader pane never ran its command: {:?}",
            command()
        );
    }

    fn start(&self, agent: &str, team: Option<&str>, session: NewTeamSession) -> TaResult {
        let mut args = vec!["start", agent];
        if let Some(team) = team {
            args.extend(["--team", team]);
        }
        args.extend(["--provider", "fake", "--bypass", "false", "--json"]);
        let mode = match session {
            NewTeamSession::Slow => "slow",
            NewTeamSession::SlowThenRefused => "refuse",
            NewTeamSession::OrderedThenRefused => "ordered",
        };
        let out = run_ta_env(&self.ws, &args, &[("PATH", self.path.as_str()), ("NEW_TEAM_SESSION", mode)]);
        self.own_sockets();
        out
    }

    /// Every start released at the same moment; results in seat order.
    fn start_together(&self, agents: &[String], team: Option<&str>, session: NewTeamSession) -> Vec<(String, TaResult)> {
        let barrier = Barrier::new(agents.len());
        let done = AtomicUsize::new(0);
        let started = Instant::now();
        let results = std::thread::scope(|scope| {
            let (done, root) = (&done, self.ws.tmux_root.path().to_owned());
            scope.spawn(move || {
                while done.load(Ordering::SeqCst) < agents.len() && started.elapsed() < SLOW_START {
                    std::thread::sleep(POLL);
                }
                if done.load(Ordering::SeqCst) < agents.len() {
                    self.note_stall(format!("starts still running after {SLOW_START:?}; lab processes: {}", self.processes(&root)));
                }
            });
            let handles: Vec<_> = agents
                .iter()
                .map(|agent| {
                    let barrier = &barrier;
                    scope.spawn(move || {
                        barrier.wait();
                        let out = self.start(agent, team, session);
                        done.fetch_add(1, Ordering::SeqCst);
                        if started.elapsed() >= SLOW_START {
                            self.note_stall(format!("{agent} returned after {:.1?}", started.elapsed()));
                        }
                        (agent.clone(), out)
                    })
                })
                .collect();
            handles.into_iter().map(|handle| handle.join().unwrap()).collect::<Vec<_>>()
        });
        self.own_sockets();
        results
    }

    fn note_stall(&self, note: String) {
        self.stalls.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(note);
    }

    fn stalls(&self) -> String {
        let stalls = self.stalls.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if stalls.is_empty() { "none".into() } else { stalls.join(" | ") }
    }

    /// Processes of this lab (its workspace or private tmux root), with their parents and ages.
    fn processes(&self, root: &Path) -> String {
        let ws = self.ws.path().display().to_string();
        let root = root.display().to_string();
        let out = Command::new("ps").args(["-A", "-o", "pid=,ppid=,etime=,command="]).output();
        let text = out.map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default();
        let lines: Vec<&str> = text.lines().filter(|line| line.contains(&ws) || line.contains(&root)).take(40).collect();
        lines.join(" ; ")
    }

    /// Register every SUT-created `ta-*` endpoint so Drop kills exactly them.
    fn own_sockets(&self) {
        let Ok(raw) = fs::read_to_string(self.ws.state_json_path()) else { return };
        let state: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
        let mut sockets = vec![state["tmux_socket"].clone(), state["leader_receiver"]["tmux_socket"].clone()];
        for team in state["teams"].as_object().into_iter().flat_map(|teams| teams.values()) {
            sockets.push(team["tmux_socket"].clone());
            sockets.push(team["leader_receiver"]["tmux_socket"].clone());
        }
        let mut seen: Vec<PathBuf> = Vec::new();
        for socket in sockets.iter().filter_map(Value::as_str).filter(|s| !s.is_empty()) {
            let path = PathBuf::from(socket);
            let sut_owned = path.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("ta-"))
                && path.parent().and_then(Path::file_name).and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("tmux-"));
            if sut_owned && path.exists() && !seen.contains(&path) {
                self.ws.register_owned_tmux_socket(&path);
                seen.push(path);
            }
        }
    }

    /// A running team `current` with one seat, as a leader has before it starts a second team.
    fn with_running_team(self) -> Self {
        let out = self.start("w0", None, NewTeamSession::Slow);
        let body = out.json();
        assert!(out.is_success() && body["ok"] == true, "precondition: the first team starts: {}", out.stdout);
        assert_eq!(self.ws.read_state()["active_team_key"], "current", "precondition: {}", self.ws.read_state());
        self
    }

    fn new_team_sessions_opened(&self) -> usize {
        fs::read_to_string(&self.log).map(|text| text.lines().count()).unwrap_or(0)
    }
}

fn seats() -> Vec<String> {
    (1..=SEATS).map(|n| format!("c{n}")).collect()
}

fn receipt_error(out: &TaResult) -> String {
    let body: Value = serde_json::from_str(&out.stdout).unwrap_or(Value::Null);
    let nested = body["steps"].as_array().into_iter().flatten().filter_map(|step| step["error"].as_str());
    let error = body["error"].as_str().into_iter().chain(nested).collect::<Vec<_>>().join(" | ");
    if error.is_empty() && !out.is_success() {
        let raw = format!("{} {}", out.stdout, out.stderr).split_whitespace().collect::<Vec<_>>().join(" ");
        return raw.chars().take(600).collect();
    }
    error
}

fn summary(results: &[(String, TaResult)]) -> String {
    results
        .iter()
        .map(|(agent, out)| {
            // Keep the head and the tail: a spawn error embeds the whole tmux argv in between.
            let error: Vec<char> = receipt_error(out).chars().collect();
            let error: String = if error.len() > 420 {
                format!("{} … {}", error[..140].iter().collect::<String>(), error[error.len() - 280..].iter().collect::<String>())
            } else {
                error.into_iter().collect()
            };
            format!("{agent}: exit={} error={error:?}", out.exit_code)
        })
        .collect::<Vec<_>>()
        .join("; ")
}

fn pane_text(socket: &str, target: &str) -> String {
    Command::new("tmux")
        .args(["-S", socket, "capture-pane", "-p", "-J", "-S", "-200", "-t", target])
        .stdin(Stdio::null())
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default()
}

/// What the workspace holds of the new team: its team entry, any of its seat rows in any copy,
/// and its runtime spec.
fn new_team_remains(lab: &Lab, agents: &[String]) -> Vec<String> {
    let state = lab.ws.read_state();
    let mut remains = Vec::new();
    if state["teams"].get(NEW_TEAM).is_some() {
        remains.push(format!("teams.{NEW_TEAM} = {}", state["teams"][NEW_TEAM]));
    }
    for agent in agents {
        if state["agents"].get(agent).is_some() {
            remains.push(format!("agents.{agent} = {}", state["agents"][agent]));
        }
        for (key, team) in state["teams"].as_object().into_iter().flatten() {
            if team["agents"].get(agent).is_some() {
                remains.push(format!("teams.{key}.agents.{agent}"));
            }
        }
    }
    let spec = team_agent::model::paths::runtime_spec_path(lab.ws.path(), NEW_TEAM);
    if spec.exists() {
        remains.push(format!("runtime spec {}", spec.display()));
    }
    remains
}

/// Concurrent valid first starts into `crew`: all ok, one team, every seat running in exactly one
/// pane of the one team session, every role file and spec entry kept.
#[track_caller]
fn assert_created_once_and_all_joined(lab: &Lab, agents: &[String], results: &[(String, TaResult)]) {
    let receipts = summary(results);
    for (agent, out) in results {
        let body: Value = serde_json::from_str(&out.stdout).unwrap_or(Value::Null);
        let error = receipt_error(out);
        assert!(
            out.is_success() && body["ok"] == true,
            "first teammate contract: concurrent valid starts into a team that does not exist yet all \
             answer ok; {agent} did not. receipts: {receipts}"
        );
        assert!(
            !RACE_FAILURES.iter().any(|failure| out.stdout.contains(failure))
                && !agents.iter().any(|other| other != agent && error.contains(&format!("seat_busy: {other}"))),
            "first teammate contract: no start fails because another start was creating the team; \
             {agent}: {error:?}. receipts: {receipts}"
        );
    }
    let state = lab.ws.read_state();
    let team = &state["teams"][NEW_TEAM];
    assert!(team.is_object(), "first teammate contract: exactly one new team {NEW_TEAM}; state={state}; receipts: {receipts}");
    let socket = team["tmux_socket"].as_str().or(state["tmux_socket"].as_str()).unwrap_or_default().to_owned();
    let session = team["session_name"].as_str().unwrap_or_default().to_owned();
    let windows = tmux_windows_on_socket(&socket, &session);
    let spec_ids: Vec<String> = fs::read_to_string(team_agent::model::paths::runtime_spec_path(lab.ws.path(), NEW_TEAM))
        .ok()
        .and_then(|raw| yaml::loads(&raw).ok())
        .and_then(|spec| spec.get("agents").and_then(Yaml::as_list).map(<[Yaml]>::to_vec))
        .unwrap_or_default()
        .iter()
        .filter_map(|agent| agent.get("id").and_then(Yaml::as_str).map(str::to_owned))
        .collect();
    let sources = lab.ws.path().join(".team/start-source").join(NEW_TEAM).join("agents");
    for agent in agents {
        assert_eq!(
            team["agents"][agent]["status"], "running",
            "first teammate contract: every seat runs in the one new team; {agent} row={}; receipts: {receipts}",
            team["agents"][agent]
        );
        assert_eq!(
            windows.iter().filter(|window| *window == agent).count(), 1,
            "first teammate contract: every seat has exactly one pane in the one team session \
             {session}@{socket}; windows={windows:?}; socket_exists={}; slow starts: {}; receipts: {receipts}",
            Path::new(&socket).exists(),
            lab.stalls()
        );
        assert!(
            spec_ids.contains(agent) && sources.join(format!("{agent}.md")).is_file(),
            "first teammate contract: no start removes another start's spec entry or role file; {agent} \
             missing from the runtime spec (ids {spec_ids:?}) or the team's start source; receipts: {receipts}"
        );
        let marker = format!("TEAM_AGENT_FAKE_READY agent={agent}");
        assert!(
            wait_for(|| pane_text(&socket, &format!("{session}:{agent}")).contains(&marker), READY, POLL),
            "{agent} pane never came up; receipts: {receipts}"
        );
    }
}

#[test]
fn r_concurrent_first_starts_of_a_new_team_beside_a_running_team_create_it_once_and_all_join() {
    let lab = Lab::new("cfs-beside").with_running_team();
    let agents = seats();
    let results = lab.start_together(&agents, Some(NEW_TEAM), NewTeamSession::Slow);
    assert_created_once_and_all_joined(&lab, &agents, &results);
    let state = lab.ws.read_state();
    assert_eq!(
        state["teams"]["current"]["agents"]["w0"]["status"], "running",
        "the running team is untouched by the new team's creation; receipts: {}",
        summary(&results)
    );
}

#[test]
fn r_concurrent_first_starts_in_an_empty_folder_create_the_team_once_and_all_join() {
    let lab = Lab::new("cfs-empty");
    let agents = seats();
    let results = lab.start_together(&agents, Some(NEW_TEAM), NewTeamSession::Slow);
    assert_created_once_and_all_joined(&lab, &agents, &results);
}

#[test]
fn r_concurrent_failed_creations_leave_no_team_and_keep_the_active_team() {
    let lab = Lab::new("cfs-failed").with_running_team();
    let agents: Vec<String> = seats().into_iter().take(2).collect();
    let results = std::thread::scope(|scope| {
        let first = scope.spawn(|| lab.start(&agents[0], Some(NEW_TEAM), NewTeamSession::OrderedThenRefused));
        // The first start is held at its check for the new team's session; a start that instead
        // waits for another creation, or never makes that check, is not held, which is fine.
        wait_for(|| lab.held.join("pid").is_file() || first.is_finished(), READY, POLL);
        let second = lab.start(&agents[1], Some(NEW_TEAM), NewTeamSession::OrderedThenRefused);
        vec![(agents[0].clone(), first.join().unwrap()), (agents[1].clone(), second)]
    });
    let receipts = summary(&results);
    assert!(
        results.iter().all(|(_, out)| !out.is_success()),
        "precondition: the new team's session is refused, so no start can succeed; receipts: {receipts}"
    );
    let remains = new_team_remains(&lab, &agents);
    let state = lab.ws.read_state();
    let tripped = results.iter().any(|(_, out)| out.stdout.contains("rollback:") || out.stdout.contains("spec path not found"));
    assert!(
        remains.is_empty() && state["active_team_key"] == "current" && !tripped,
        "first teammate contract: a creation that fails leaves nothing behind (no team, no seat rows, no \
         runtime spec) and the active team stays where it was; a start never removes a spec, state entry \
         or file that another start wrote, so no rollback trips over another start's removal; \
         active_team_key={} remains={remains:?}; receipts: {receipts}",
        state["active_team_key"]
    );
    assert_eq!(state["teams"]["current"]["agents"]["w0"]["status"], "running", "the running team is untouched; {receipts}");
}

#[test]
fn g_a_single_start_into_a_new_team_beside_a_running_team_creates_it() {
    let lab = Lab::new("cfs-single").with_running_team();
    let agents = vec!["c1".to_string()];
    let out = lab.start("c1", Some(NEW_TEAM), NewTeamSession::Slow);
    assert_created_once_and_all_joined(&lab, &agents, &[("c1".to_string(), out)]);
    assert_eq!(lab.new_team_sessions_opened(), 1, "the shim saw the new team's session open once");
}

#[test]
fn g_a_single_failed_creation_leaves_no_team_and_keeps_the_active_team() {
    let lab = Lab::new("cfs-single-failed").with_running_team();
    let agents = vec!["c1".to_string()];
    let out = lab.start("c1", Some(NEW_TEAM), NewTeamSession::SlowThenRefused);
    assert!(!out.is_success(), "the refused session fails the start: {}", out.stdout);
    let remains = new_team_remains(&lab, &agents);
    let state = lab.ws.read_state();
    assert!(
        remains.is_empty() && state["active_team_key"] == "current",
        "a failed creation leaves nothing behind; active_team_key={} remains={remains:?}; receipt={}",
        state["active_team_key"],
        out.stdout
    );
}

#[test]
fn g_concurrent_starts_into_an_existing_team_all_join() {
    let lab = Lab::new("cfs-existing").with_running_team();
    let agents: Vec<String> = seats().into_iter().take(3).collect();
    let results = lab.start_together(&agents, None, NewTeamSession::Slow);
    let receipts = summary(&results);
    let state = lab.ws.read_state();
    for (agent, out) in &results {
        assert!(out.is_success(), "starts into an existing team all answer ok; receipts: {receipts}");
        assert_eq!(state["teams"]["current"]["agents"][agent]["status"], "running", "{agent}: receipts: {receipts}");
    }
}
