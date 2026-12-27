//! M70 Wave 3: which team a bare stop selects, and what a family stop reports when it breaks off.
//!
//! RC-4747: a caller bound to no team, in a workspace with two or more alive teams, must name the
//! team. The stop is refused with exit 2 before it claims, writes or stops anything.
//! RC-0171: once a descendant team has been stopped cleanly, every receipt of that run lists it in
//! `stopped_descendants`, also when a later team of the family fails or raises an error.
//!
//! Every team owns a real tmux session with one worker pane, and commands start inside real panes.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

// real-machine isolation: Rig::command and outside_tmux call env_clear, so no caller identity
// (including TEAM_AGENT_WORKSPACE) is inherited. Every command runs with a private HOME, workspace,
// state file and TMUX socket below the rig's own temporary root, which Rig removes on drop.
#[path = "fixtures/wp_t4/rig.rs"]
mod rig;

use rig::{success, Rig};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};
use team_agent::state::projection::project_top_level_view;

const BIN: &str = env!("CARGO_BIN_EXE_team-agent");
const PUBLIC_RESULT: &str = "M70W3_PUBLIC_RESULT";

// ── fixture ──

fn workspace(rig: &Rig) -> &str {
    rig.ws.to_str().unwrap()
}

/// An alive team whose worker runs in the tmux session named after the team.
fn live_team(rig: &Rig, key: &str, parent: Option<&str>) -> Value {
    let worker = rig.tmux(&[
        "new-session",
        "-d",
        "-s",
        key,
        "-n",
        "worker",
        "-P",
        "-F",
        "#{pane_id} #{pane_pid}",
        "-c",
        workspace(rig),
        "sleep",
        "600",
    ]);
    let (pane, pid) = worker.split_once(' ').unwrap();
    let pid: u32 = pid.parse().unwrap();
    for (field, value) in [
        ("workspace", workspace(rig)),
        ("team", key),
        ("generation", "g1"),
    ] {
        let option = format!("@team_agent_owner_{field}");
        rig.tmux(&["set-option", "-t", &format!("={key}:"), &option, value]);
    }
    let birth = team_agent_contract::host::process::process_birth_identity(pid).unwrap();
    let mut team = json!({
        "team_key": key, "active_team_key": key, "session_name": key, "status": "alive",
        "generation": "g1", "team_depth": 0, "tasks": [],
        "tmux_socket": rig.root.join("s"),
        "agents": {"worker": {
            "agent_id": "worker", "provider": "fake", "window": "worker", "status": "running",
            "owner_team_id": key, "pane_id": pane, "pane_pid": pid, "pane_birth_identity": birth
        }},
    });
    if let Some(parent) = parent {
        team["parent_team_key"] = json!(parent);
        team["team_depth"] = json!(1);
    }
    team
}

fn write_state(rig: &Rig, state: &Value) {
    fs::write(rig.state_path(), serde_json::to_vec_pretty(state).unwrap()).unwrap();
}

fn seed(rig: &Rig, active: &str, teams: &[(&str, Value)]) {
    let teams: serde_json::Map<_, _> = teams
        .iter()
        .map(|(key, team)| ((*key).to_owned(), team.clone()))
        .collect();
    let state = json!({"active_team_key": active, "teams": teams});
    write_state(rig, &project_top_level_view(&state, active));
}

/// Change one team's entry in the state file, as another command would.
fn edit_team(rig: &Rig, key: &str, edit: impl FnOnce(&mut Value)) {
    let mut state = rig.state();
    edit(&mut state["teams"][key]);
    let active = state["active_team_key"].as_str().unwrap().to_owned();
    write_state(rig, &project_top_level_view(&state, &active));
}

fn sessions(rig: &Rig) -> Vec<String> {
    let mut names: Vec<_> = rig
        .tmux(&["list-sessions", "-F", "#{session_name}"])
        .lines()
        .map(str::to_owned)
        .collect();
    names.sort();
    names
}

/// Run a program inside `pane`, from `cwd`.
fn in_pane(rig: &Rig, pane: &str, cwd: &Path, argv: &[&str]) -> Command {
    let mut command = rig.team_cmd(pane, "stop");
    command
        .env("PANE_TEST_CWD", cwd)
        .env("PANE_TEST_ARGV", json!(argv).to_string());
    command
}

fn cli(rig: &Rig, pane: &str, cwd: &Path, args: &[&str]) -> Output {
    let argv: Vec<_> = std::iter::once(BIN).chain(args.iter().copied()).collect();
    in_pane(rig, pane, cwd, &argv).output().unwrap()
}

/// The same command from a caller that is in no tmux pane at all.
fn outside_tmux(rig: &Rig, args: &[&str]) -> Output {
    Command::new(BIN)
        .args(args)
        .env_clear()
        .current_dir(&rig.ws)
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("HOME", rig.root.join("home"))
        .env("TMPDIR", rig.root.join("tmp"))
        .env("TEAM_AGENT_TEST_TMP", rig.root.join("tmp"))
        .env("TMUX_TMPDIR", rig.root.join("tm"))
        .env("LC_ALL", "C")
        .output()
        .unwrap()
}

fn all_text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn receipt(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("no JSON receipt ({error}): {}", all_text(output)))
}

// ── RC-4747: a caller bound to no team must name one of several alive teams ──

/// Three alive teams nobody leads and one stopped team; `active` is the top-level view.
fn several_teams(active: &str) -> Rig {
    let rig = Rig::new();
    let mut stopped = live_team(&rig, "aaa", None);
    rig.tmux(&["kill-session", "-t", "=aaa"]);
    stopped["status"] = json!("shutdown");
    stopped["agents"]["worker"]["status"] = json!("stopped");
    let teams = [
        ("beta", live_team(&rig, "beta", None)),
        ("alpha", live_team(&rig, "alpha", None)),
        ("gamma", live_team(&rig, "gamma", None)),
        ("aaa", stopped),
    ];
    seed(&rig, active, &teams);
    rig
}

/// Everything a refused stop must leave alone: files (state, events, error logs, host registry)
/// and every pane with its process. Empty lock files are not a record of anything.
#[derive(Debug, PartialEq)]
struct Untouched {
    files: BTreeMap<PathBuf, String>,
    panes: String,
}

fn untouched(rig: &Rig) -> Untouched {
    fn walk(dir: &Path, files: &mut BTreeMap<PathBuf, String>) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let kind = entry.file_type().unwrap();
            if kind.is_dir() {
                walk(&entry.path(), files);
            } else if kind.is_file() {
                let bytes = fs::read(entry.path()).unwrap();
                let lock = entry.path().extension().is_some_and(|ext| ext == "lock");
                if !(lock && bytes.is_empty()) {
                    files.insert(entry.path(), String::from_utf8_lossy(&bytes).into_owned());
                }
            }
        }
    }
    let mut files = BTreeMap::new();
    walk(&rig.ws, &mut files);
    walk(&rig.root.join("home"), &mut files);
    Untouched {
        files,
        panes: rig.tmux(&[
            "list-panes",
            "-a",
            "-F",
            "#{session_name} #{pane_id} #{pane_pid} #{pane_dead}",
        ]),
    }
}

fn assert_must_name_a_team(rig: &Rig, keys: &str, run: impl FnOnce() -> Output) {
    let before = untouched(rig);
    let output = run();
    let text = all_text(&output);
    let message = format!(
        "stop: workspace has multiple alive teams ({keys}); pass `--team <key>` to choose one"
    );
    assert_eq!(
        output.status.code(),
        Some(2),
        "a stop that names none of several alive teams is a usage error: {text}"
    );
    assert!(text.contains(&message), "expected {message:?} in: {text}");
    assert_eq!(untouched(rig), before, "the refused stop had an effect");
}

const THREE: &str = "alpha, beta, gamma";

#[test]
fn bare_stop_refuses_to_guess_whichever_team_is_active() {
    for active in ["alpha", "beta", "gamma", "aaa"] {
        let rig = several_teams(active);
        assert_must_name_a_team(&rig, THREE, || {
            cli(&rig, "%0", &rig.ws, &["stop", "--json"])
        });
    }
}

#[test]
fn human_and_json_refusals_say_the_same() {
    let rig = several_teams("beta");
    assert_must_name_a_team(&rig, THREE, || cli(&rig, "%0", &rig.ws, &["stop"]));
    let output = cli(&rig, "%0", &rig.ws, &["stop", "--json"]);
    assert_eq!(output.status.code(), Some(2), "{}", all_text(&output));
    assert_eq!(receipt(&output)["ok"], false);
}

/// The closed flag table refuses `stop --dry-run` before any team is selected, and the frozen
/// wp_t7 golden pins that wording. Either usage error keeps the promise: exit 2, no effect.
#[test]
fn dry_run_is_a_usage_error_without_effect_control() {
    for form in [&["stop"][..], &["team", "stop"]] {
        let rig = several_teams("beta");
        let before = untouched(&rig);
        let args = [form, &["--dry-run", "--json"]].concat();
        let output = cli(&rig, "%0", &rig.ws, &args);
        assert_eq!(output.status.code(), Some(2), "{}", all_text(&output));
        assert_eq!(untouched(&rig), before, "the refused stop had an effect");
    }
}

#[test]
fn team_stop_refuses_like_stop() {
    let rig = several_teams("beta");
    assert_must_name_a_team(&rig, THREE, || {
        cli(&rig, "%0", &rig.ws, &["team", "stop", "--json"])
    });
}

#[test]
fn stop_from_a_direct_child_directory_is_refused() {
    let rig = several_teams("beta");
    let child = rig.ws.join("child");
    fs::create_dir(&child).unwrap();
    assert_must_name_a_team(&rig, THREE, || cli(&rig, "%0", &child, &["stop", "--json"]));
}

#[test]
fn stop_from_the_dot_team_directory_is_refused() {
    let rig = several_teams("beta");
    assert_must_name_a_team(&rig, THREE, || {
        cli(&rig, "%0", &rig.ws.join(".team"), &["stop", "--json"])
    });
}

#[test]
fn stop_from_outside_tmux_with_an_explicit_workspace_is_refused() {
    let rig = several_teams("beta");
    assert_must_name_a_team(&rig, THREE, || {
        outside_tmux(&rig, &["stop", "--workspace", workspace(&rig), "--json"])
    });
}

/// Alive teams `a` (led from `%0` and active) and `b` (led by nobody).
fn led_team_and_sibling() -> Rig {
    let rig = Rig::new();
    let teams = [
        ("a", live_team(&rig, "a", None)),
        ("b", live_team(&rig, "b", None)),
    ];
    seed(&rig, "a", &teams);
    success(&rig.claim("%0", true));
    rig
}

#[test]
fn a_leader_that_reopened_its_terminal_must_name_the_team() {
    let rig = led_team_and_sibling();
    let reopened = rig.open_pane(false, "reopened");
    rig.tmux(&["kill-pane", "-t", "%0"]);
    assert_must_name_a_team(&rig, "a, b", || {
        cli(&rig, &reopened, &rig.ws, &["stop", "--json"])
    });
}

fn assert_only_stopped(rig: &Rig, output: &Output, stopped: &str, kept: &str) {
    let value = receipt(output);
    assert_eq!(output.status.code(), Some(0), "{value}");
    assert_eq!(value["ok"], true, "{value}");
    assert_eq!(value["scope"]["team"], stopped, "{value}");
    let live = sessions(rig);
    assert!(!live.iter().any(|name| name == stopped), "{live:?}");
    assert!(live.iter().any(|name| name == kept), "{live:?}");
    let state = rig.state();
    assert_eq!(state["teams"][stopped]["status"], "shutdown");
    assert_eq!(state["teams"][kept]["status"], "alive");
    assert_eq!(
        state["teams"][kept]["agents"]["worker"]["status"],
        "running"
    );
}

#[test]
fn a_bound_leader_still_stops_its_own_team_control() {
    let rig = led_team_and_sibling();
    // The active team is the sibling: the caller's own binding decides.
    let state = rig.state();
    write_state(&rig, &project_top_level_view(&state, "b"));
    let output = cli(&rig, "%0", &rig.ws, &["stop", "--json"]);
    assert_only_stopped(&rig, &output, "a", "b");
}

#[test]
fn an_explicit_team_is_still_stopped_control() {
    let rig = several_teams("beta");
    let output = cli(&rig, "%0", &rig.ws, &["stop", "--team", "gamma", "--json"]);
    assert_only_stopped(&rig, &output, "gamma", "beta");
}

#[test]
fn the_only_alive_team_is_still_stopped_control() {
    let rig = Rig::new();
    let mut stopped = live_team(&rig, "old", None);
    rig.tmux(&["kill-session", "-t", "=old"]);
    stopped["status"] = json!("shutdown");
    stopped["agents"]["worker"]["status"] = json!("stopped");
    let teams = [("only", live_team(&rig, "only", None)), ("old", stopped)];
    seed(&rig, "old", &teams);
    let output = cli(&rig, "%0", &rig.ws, &["stop", "--json"]);
    let value = receipt(&output);
    assert_eq!(output.status.code(), Some(0), "{value}");
    assert_eq!(value["ok"], true, "{value}");
    assert_eq!(value["scope"]["team"], "only", "{value}");
    assert_eq!(sessions(&rig), ["claim"]);
    assert_eq!(rig.state()["teams"]["only"]["status"], "shutdown");
}

// ── RC-0171: a family stop that breaks off still names the teams it stopped ──

/// Root `a` with children `kid1` and `kid2`, grandchild `zgrand` below `kid1`, and an unrelated
/// `other`. The stop order is zgrand, kid1, kid2, a.
fn family() -> Rig {
    let rig = Rig::new();
    let mut grand = live_team(&rig, "zgrand", Some("kid1"));
    grand["team_depth"] = json!(2);
    let teams = [
        ("a", live_team(&rig, "a", None)),
        ("kid1", live_team(&rig, "kid1", Some("a"))),
        ("kid2", live_team(&rig, "kid2", Some("a"))),
        ("zgrand", grand),
        ("other", live_team(&rig, "other", None)),
    ];
    seed(&rig, "a", &teams);
    rig
}

/// The team's stop returns a receipt that is not clean: its session no longer proves its owner.
fn make_unclean(rig: &Rig, key: &str) {
    let target = format!("={key}:");
    rig.tmux(&[
        "set-option",
        "-u",
        "-t",
        &target,
        "@team_agent_owner_workspace",
    ]);
}

/// Another leader owns the team, so the caller may not stop it: that stop raises an error.
fn owned_by_another_leader(rig: &Rig, team: &mut Value) {
    team["owner_epoch"] = json!(1);
    team["team_owner"] = json!({
        "pane_id": "%77", "provider": "fake", "owner_epoch": 1,
        "leader_session_uuid": "another-leader", "tmux_socket": rig.root.join("s"),
    });
}

const OWNER_ERROR: &str = "team_owner_mismatch";

/// Another command commits `edit` while the first descendant is being stopped: the rig's tmux
/// publishes the prepared state file just before it runs the first `kill-session`.
fn during_first_stop(rig: &Rig, key: &str, edit: impl FnOnce(&mut Value)) {
    let mut state = rig.state();
    edit(&mut state["teams"][key]);
    let active = state["active_team_key"].as_str().unwrap().to_owned();
    let next = rig.root.join("next.json");
    fs::write(&next, project_top_level_view(&state, &active).to_string()).unwrap();
    let script = format!(
        "#!/bin/sh\ncase \" $* \" in *\" kill-session \"*) if test -f '{0}'; then mv '{0}' '{1}'; fi;; esac\nexec \"$REAL_TMUX\" \"$@\"\n",
        next.display(),
        rig.state_path().display()
    );
    fs::write(rig.root.join("bin/tmux"), script).unwrap();
}

fn stop_family(rig: &Rig) -> (Option<i32>, Value) {
    let output = cli(rig, "%0", &rig.ws, &["stop", "--team", "a", "--json"]);
    (output.status.code(), receipt(&output))
}

/// The failed top-level answer; returns its shutdown step.
fn failed_step(code: Option<i32>, value: &Value) -> &Value {
    assert_eq!(code, Some(1), "{value}");
    assert_eq!(value["ok"], false, "{value}");
    assert_eq!(value["status"], "failed", "not partial: {value}");
    assert_eq!(value["current_state"], "unknown", "{value}");
    assert_eq!(value["scope"]["team"], "a", "{value}");
    let steps = value["steps"].as_array().unwrap();
    assert_eq!(steps.len(), 1, "{value}");
    assert_eq!(steps[0]["action"], "shutdown", "{value}");
    assert_eq!(steps[0]["ok"], false, "{value}");
    assert!(
        steps[0].get("team").is_none(),
        "the scope already names the team: {value}"
    );
    &steps[0]
}

fn assert_descendant_failed(step: &Value, descendant: &str) {
    assert_eq!(step["status"], "dirty_state", "{step}");
    assert_eq!(step["reason"], "descendant_shutdown_failed", "{step}");
    assert_eq!(step["descendant"], descendant, "{step}");
}

/// `stopped` were really stopped, `kept` were not touched.
fn assert_family(rig: &Rig, stopped: &[&str], kept: &[&str]) {
    let (live, state) = (sessions(rig), rig.state());
    for key in stopped {
        assert!(!live.iter().any(|name| name == key), "{key}: {live:?}");
        assert_eq!(state["teams"][key]["status"], "shutdown", "{key}");
    }
    for key in kept {
        assert!(live.iter().any(|name| name == key), "{key}: {live:?}");
        assert_ne!(state["teams"][key]["status"], "shutdown", "{key}");
    }
}

#[test]
fn a_clean_family_stop_lists_descendants_in_stop_order_control() {
    let rig = family();
    let (code, value) = stop_family(&rig);
    assert_eq!(code, Some(0), "{value}");
    assert_eq!(value["ok"], true, "{value}");
    let step = &value["steps"][0];
    assert_eq!(
        step["stopped_descendants"],
        json!(["zgrand", "kid1", "kid2"]),
        "{value}"
    );
    assert!(step.get("descendant").is_none(), "{value}");
    assert_family(&rig, &["zgrand", "kid1", "kid2", "a"], &["other"]);
}

#[test]
fn an_unclean_descendant_receipt_lists_the_teams_already_stopped() {
    let rig = family();
    make_unclean(&rig, "kid2");
    let (code, value) = stop_family(&rig);
    let step = failed_step(code, &value);
    assert_descendant_failed(step, "kid2");
    assert_eq!(step["descendant_receipt"]["ok"], false, "{value}");
    assert_family(&rig, &["zgrand", "kid1"], &["kid2", "a", "other"]);
    assert_eq!(
        step["stopped_descendants"],
        json!(["zgrand", "kid1"]),
        "{value}"
    );
}

#[test]
fn an_unclean_first_descendant_lists_nothing_control() {
    let rig = family();
    make_unclean(&rig, "zgrand");
    let (code, value) = stop_family(&rig);
    let step = failed_step(code, &value);
    assert_descendant_failed(step, "zgrand");
    assert!(step["descendant_receipt"].is_object(), "{value}");
    assert!(step.get("stopped_descendants").is_none(), "{value}");
    assert_family(&rig, &[], &["zgrand", "kid1", "kid2", "a", "other"]);
}

#[test]
fn a_descendant_error_after_a_clean_stop_becomes_a_receipt() {
    let rig = family();
    edit_team(&rig, "kid2", |team| owned_by_another_leader(&rig, team));
    let (code, value) = stop_family(&rig);
    assert_family(&rig, &["zgrand", "kid1"], &["kid2", "a", "other"]);
    let step = failed_step(code, &value);
    assert_descendant_failed(step, "kid2");
    assert_eq!(
        step["stopped_descendants"],
        json!(["zgrand", "kid1"]),
        "{value}"
    );
    assert!(
        step["error"].as_str().unwrap().contains(OWNER_ERROR),
        "{value}"
    );
    assert!(step.get("descendant_receipt").is_none(), "{value}");
}

/// kid1 moves to another parent while its own child is being stopped.
#[test]
fn a_descendant_that_changed_parent_during_the_stop_becomes_a_receipt() {
    let rig = family();
    during_first_stop(&rig, "kid1", |team| {
        team["parent_team_key"] = json!("other");
    });
    let (code, value) = stop_family(&rig);
    assert_family(&rig, &["zgrand"], &["kid1", "kid2", "a", "other"]);
    let step = failed_step(code, &value);
    assert_descendant_failed(step, "kid1");
    assert_eq!(step["stopped_descendants"], json!(["zgrand"]), "{value}");
    assert!(
        step["error"].as_str().unwrap().contains("changed parent"),
        "{value}"
    );
    assert!(step.get("descendant_receipt").is_none(), "{value}");
}

/// Another leader takes the root over while its first descendant is being stopped.
#[test]
fn a_root_error_after_its_descendants_stopped_becomes_a_receipt() {
    let rig = family();
    during_first_stop(&rig, "a", |team| owned_by_another_leader(&rig, team));
    let (code, value) = stop_family(&rig);
    assert_family(&rig, &["zgrand", "kid1", "kid2"], &["a", "other"]);
    let step = failed_step(code, &value);
    assert_eq!(step["status"], "failed", "{value}");
    assert_eq!(
        step["stopped_descendants"],
        json!(["zgrand", "kid1", "kid2"]),
        "{value}"
    );
    assert!(
        step["error"].as_str().unwrap().contains(OWNER_ERROR),
        "{value}"
    );
    for absent in ["reason", "descendant", "descendant_receipt"] {
        assert!(step.get(absent).is_none(), "{absent}: {value}");
    }
}

/// Nothing was stopped yet, so the original error is still the whole answer.
#[test]
fn an_error_before_anything_stopped_is_unchanged_control() {
    let rig = family();
    edit_team(&rig, "zgrand", |team| owned_by_another_leader(&rig, team));
    let (code, value) = stop_family(&rig);
    let step = failed_step(code, &value);
    assert!(
        step["error"].as_str().unwrap().contains(OWNER_ERROR),
        "{value}"
    );
    for absent in [
        "status",
        "reason",
        "descendant",
        "descendant_receipt",
        "stopped_descendants",
    ] {
        assert!(step.get(absent).is_none(), "{absent}: {value}");
    }
    assert_family(&rig, &[], &["zgrand", "kid1", "kid2", "a", "other"]);
}

/// Call the public `shutdown` for team `a` inside the rig's pane, by running `test` again there.
/// `Err` holds the text of a returned error.
fn public_shutdown(rig: &Rig, test: &str) -> Result<Value, String> {
    let exe = std::env::current_exe().unwrap();
    let file = rig.root.join("public.json");
    let output = in_pane(
        rig,
        "%0",
        &rig.ws,
        &[exe.to_str().unwrap(), "--exact", test, "--nocapture"],
    )
    .env(PUBLIC_RESULT, &file)
    .output()
    .unwrap();
    assert!(output.status.success(), "{}", all_text(&output));
    let result: Value = serde_json::from_slice(&fs::read(file).unwrap()).unwrap();
    match result.get("error_text") {
        Some(text) => Err(text.as_str().unwrap().to_owned()),
        None => Ok(result["receipt"].clone()),
    }
}

/// True in the re-run started by `public_shutdown`, after it has made the call.
fn ran_public_shutdown() -> bool {
    let Some(file) = std::env::var_os(PUBLIC_RESULT) else {
        return false;
    };
    let workspace = std::env::current_dir().unwrap();
    let result = match team_agent::cli::lifecycle_port::shutdown(&workspace, true, Some("a")) {
        Ok(receipt) => json!({ "receipt": receipt }),
        Err(error) => json!({"error_text": error.to_string()}),
    };
    fs::write(file, result.to_string()).unwrap();
    true
}

fn fields(receipt: &Value) -> Vec<&str> {
    let mut fields: Vec<_> = receipt
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    fields.sort_unstable();
    fields
}

#[test]
fn the_public_call_returns_a_receipt_for_a_descendant_error() {
    if ran_public_shutdown() {
        return;
    }
    let rig = family();
    edit_team(&rig, "kid2", |team| owned_by_another_leader(&rig, team));
    let receipt = public_shutdown(
        &rig,
        "the_public_call_returns_a_receipt_for_a_descendant_error",
    )
    .unwrap_or_else(|error| panic!("the stopped teams are lost in a bare error: {error}"));
    assert_eq!(
        fields(&receipt),
        [
            "descendant",
            "error",
            "ok",
            "reason",
            "status",
            "stopped_descendants",
            "team"
        ],
        "{receipt}"
    );
    assert_eq!(receipt["ok"], false, "{receipt}");
    assert_eq!(receipt["team"], "a", "{receipt}");
    assert_descendant_failed(&receipt, "kid2");
    assert_eq!(receipt["stopped_descendants"], json!(["zgrand", "kid1"]));
}

#[test]
fn the_public_call_returns_a_receipt_for_a_root_error() {
    if ran_public_shutdown() {
        return;
    }
    let rig = family();
    during_first_stop(&rig, "a", |team| owned_by_another_leader(&rig, team));
    let receipt = public_shutdown(&rig, "the_public_call_returns_a_receipt_for_a_root_error")
        .unwrap_or_else(|error| panic!("the stopped teams are lost in a bare error: {error}"));
    assert_eq!(
        fields(&receipt),
        ["error", "ok", "status", "stopped_descendants", "team"],
        "{receipt}"
    );
    assert_eq!(receipt["ok"], false, "{receipt}");
    assert_eq!(receipt["status"], "failed", "{receipt}");
    assert_eq!(receipt["team"], "a", "{receipt}");
    assert_eq!(
        receipt["stopped_descendants"],
        json!(["zgrand", "kid1", "kid2"])
    );
}

#[test]
fn the_public_call_still_returns_an_error_when_nothing_stopped_control() {
    if ran_public_shutdown() {
        return;
    }
    let rig = family();
    edit_team(&rig, "zgrand", |team| owned_by_another_leader(&rig, team));
    let error = public_shutdown(
        &rig,
        "the_public_call_still_returns_an_error_when_nothing_stopped_control",
    )
    .unwrap_err();
    assert!(error.contains(OWNER_ERROR), "{error}");
}
