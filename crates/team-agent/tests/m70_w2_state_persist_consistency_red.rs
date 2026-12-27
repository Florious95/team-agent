//! M70 Wave 2: team stop writes back only what the lock-held state file still supports.
//!
//! RC-0394: after a scoped clean stop, promoting a live sibling takes only the team name from
//! the caller. Everything else comes from the file read under the save lock, and a promotion
//! whose conditions no longer hold there changes nothing and succeeds.
//! RC-0406: a clean stop that meets a takeover is refused, keeps the confirmed worker stops and
//! the new binding, and leaves the team its own status instead of a `shutdown` mark.
//!
//! "Concurrent" writes land between the caller's read and its save, as another process's would.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

// real-machine isolation: Rig::command clears the inherited environment, including TEAM_AGENT_WORKSPACE.
// Rig::team_cmd runs the CLI with a private HOME, workspace, state file and TMUX socket.
#[path = "fixtures/wp_t4/rig.rs"]
mod rig;

use rig::{success, Gate, Rig};
use serde_json::{json, Value};
use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU32, Ordering},
    time::Duration,
};
use team_agent::state::{
    persist::{load_runtime_state, runtime_state_path},
    projection::project_top_level_view,
    repository::{StateRepository, StateWriteIntent},
    StateError,
};

static NEXT: AtomicU32 = AtomicU32::new(0);

struct Workspace(PathBuf);

impl Workspace {
    fn new(state: &Value) -> Self {
        let root = fs::canonicalize(std::env::temp_dir())
            .unwrap()
            .join(format!(
                "m70w2-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
        fs::create_dir_all(runtime_state_path(&root).parent().unwrap()).unwrap();
        let workspace = Self(root);
        workspace.write(state);
        workspace
    }

    /// Ownership lives in the team entries; saved documents carry no top-level copy.
    fn write(&self, state: &Value) {
        let mut state = state.clone();
        for field in ["team_owner", "leader_receiver", "owner_epoch"] {
            state.as_object_mut().unwrap().remove(field);
        }
        fs::write(
            runtime_state_path(&self.0),
            serde_json::to_vec_pretty(&state).unwrap(),
        )
        .unwrap();
    }

    fn load(&self) -> Value {
        load_runtime_state(&self.0).unwrap()
    }

    /// Another command commits an edit of the current document; returns what it left behind.
    fn concurrently(&self, edit: impl FnOnce(&mut Value)) -> Value {
        let mut latest = self.load();
        edit(&mut latest);
        self.write(&latest);
        self.load()
    }

    fn save(&self, intent: StateWriteIntent<'_>, state: &Value) -> Result<(), StateError> {
        StateRepository::new(&self.0).save(intent, state)
    }

    fn promote(&self, caller: &Value) -> Result<(), StateError> {
        self.save(StateWriteIntent::PromoteLiveSiblingAfterShutdown, caller)
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn binding(pane: &str, epoch: u64) -> Value {
    json!({"pane_id": pane, "provider": "fake", "owner_epoch": epoch,
        "leader_session_uuid": format!("uuid-{}", pane.trim_start_matches('%'))})
}

fn team(key: &str, status: &str, worker: &str) -> Value {
    json!({
        "team_key": key, "session_name": format!("team-{key}"), "status": status,
        "team_owner": binding(&format!("%{key}-leader"), 1), "owner_epoch": 1,
        "leader_receiver": binding(&format!("%{key}-leader"), 1),
        "agents": {"worker": {"agent_id": "worker", "provider": "fake", "status": worker,
            "pane_id": format!("%{key}-worker")}},
    })
}

/// A workspace document whose top-level view is `active`.
fn document(active: &str, teams: &[(&str, Value)]) -> Value {
    let teams: serde_json::Map<_, _> = teams
        .iter()
        .map(|(key, row)| ((*key).to_owned(), row.clone()))
        .collect();
    project_top_level_view(&json!({"active_team_key": active, "teams": teams}), active)
}

// ── RC-0394: promotion after a scoped clean stop ──

/// `alpha` has just been stopped and is still active; `beta` and `delta` still run.
fn after_alpha_stopped() -> Workspace {
    let mut alpha = team("alpha", "shutdown", "stopped");
    alpha["leader_receiver"] = Value::Null;
    Workspace::new(&document(
        "alpha",
        &[
            ("alpha", alpha),
            ("beta", team("beta", "alive", "running")),
            ("delta", team("delta", "alive", "running")),
        ],
    ))
}

/// The promotion document a stop builds from the state it read.
fn promotion_of_beta(workspace: &Workspace) -> Value {
    project_top_level_view(&workspace.load(), "beta")
}

fn assert_beta_promoted_from(workspace: &Workspace, latest: &Value) {
    let saved = workspace.load();
    assert_eq!(
        saved["teams"], latest["teams"],
        "promotion must keep every team entry exactly as the lock-held file has it"
    );
    assert_eq!(saved["active_team_key"], "beta");
    assert_eq!(saved["session_name"], "team-beta");
    assert_eq!(saved["status"], latest["teams"]["beta"]["status"]);
    assert_eq!(
        saved["agents"]["worker"]["pane_id"],
        latest["teams"]["beta"]["agents"]["worker"]["pane_id"],
        "the top-level view must show the lock-held record of the promoted team"
    );
}

#[test]
fn uncontended_promotion_publishes_the_live_sibling_control() {
    let workspace = after_alpha_stopped();
    let caller = promotion_of_beta(&workspace);
    let latest = workspace.load();
    workspace.promote(&caller).unwrap();
    assert_beta_promoted_from(&workspace, &latest);
    assert_eq!(workspace.load()["teams"]["alpha"]["status"], "shutdown");
}

#[test]
fn promotion_keeps_a_team_added_after_the_callers_read() {
    let workspace = after_alpha_stopped();
    let caller = promotion_of_beta(&workspace);
    let latest = workspace.concurrently(|state| {
        state["teams"]["gamma"] = team("gamma", "alive", "running");
    });
    workspace.promote(&caller).unwrap();
    assert!(
        workspace.load()["teams"]["gamma"].is_object(),
        "a team started while alpha was stopping was lost from the state file"
    );
    assert_beta_promoted_from(&workspace, &latest);
}

#[test]
fn promotion_does_not_revert_teams_changed_after_the_callers_read() {
    let workspace = after_alpha_stopped();
    let caller = promotion_of_beta(&workspace);
    let latest = workspace.concurrently(|state| {
        let delta = &mut state["teams"]["delta"];
        delta["status"] = json!("shutdown");
        delta["leader_receiver"] = Value::Null;
        delta["agents"]["worker"]["status"] = json!("stopped");
        let beta = &mut state["teams"]["beta"];
        beta["status"] = json!("degraded");
        beta["owner_epoch"] = json!(2);
        beta["team_owner"] = binding("%beta-next", 2);
        beta["leader_receiver"] = binding("%beta-next", 2);
        beta["agents"]["helper"] = json!({"agent_id": "helper", "provider": "fake",
            "status": "running", "pane_id": "%beta-helper"});
    });
    workspace.promote(&caller).unwrap();
    assert_beta_promoted_from(&workspace, &latest);
}

#[test]
fn promotion_takes_only_the_team_name_from_the_caller() {
    let workspace = after_alpha_stopped();
    let latest = workspace.load();
    let result = workspace.promote(&json!({"active_team_key": "beta"}));
    assert!(result.is_ok(), "the team name alone is enough: {result:?}");
    assert_beta_promoted_from(&workspace, &latest);

    let workspace = after_alpha_stopped();
    let latest = workspace.load();
    let mut caller = promotion_of_beta(&workspace);
    caller["status"] = json!("invented");
    caller["invented"] = json!(true);
    caller["teams"]["beta"]["invented"] = json!(true);
    caller["teams"]["invented"] = team("invented", "alive", "running");
    let result = workspace.promote(&caller);
    assert!(
        result.is_ok(),
        "caller content is not consulted: {result:?}"
    );
    assert_beta_promoted_from(&workspace, &latest);
    assert!(workspace.load().get("invented").is_none());
}

#[test]
fn promotion_reads_the_file_only_after_it_holds_the_save_lock() {
    let workspace = after_alpha_stopped();
    let caller = promotion_of_beta(&workspace);
    let lock = fs::File::create(runtime_state_path(&workspace.0).with_file_name("state-save.lock"))
        .unwrap();
    lock.lock().unwrap();
    let latest = std::thread::scope(|scope| {
        let (started, wait) = std::sync::mpsc::channel();
        let promotion = scope.spawn({
            let (workspace, caller) = (&workspace, &caller);
            move || {
                started.send(()).unwrap();
                workspace.promote(caller)
            }
        });
        wait.recv().unwrap();
        // Let any read that wrongly precedes the lock happen; the writer waits up to 2 s.
        std::thread::sleep(Duration::from_millis(300));
        let latest = workspace.concurrently(|state| {
            state["teams"]["gamma"] = team("gamma", "alive", "running");
        });
        lock.unlock().unwrap();
        promotion.join().unwrap().unwrap();
        latest
    });
    assert_beta_promoted_from(&workspace, &latest);
}

/// The promotion's conditions stop holding after the caller's read.
fn assert_promotion_changes_nothing_after(edit: impl FnOnce(&mut Value)) {
    let workspace = after_alpha_stopped();
    let caller = promotion_of_beta(&workspace);
    let latest = workspace.concurrently(edit);
    let result = workspace.promote(&caller);
    assert!(result.is_ok(), "an obsolete promotion succeeds: {result:?}");
    assert_eq!(
        workspace.load(),
        latest,
        "an obsolete promotion must leave the state file unchanged"
    );
}

#[test]
fn promotion_leaves_a_newly_started_active_team_alone() {
    assert_promotion_changes_nothing_after(|state| {
        state["teams"]["gamma"] = team("gamma", "alive", "running");
        *state = project_top_level_view(state, "gamma");
    });
}

#[test]
fn promotion_leaves_a_restarted_active_team_alone() {
    assert_promotion_changes_nothing_after(|state| {
        state["teams"]["alpha"] = team("alpha", "alive", "running");
        *state = project_top_level_view(state, "alpha");
    });
}

#[test]
fn promotion_skips_a_named_team_that_stopped_meanwhile() {
    assert_promotion_changes_nothing_after(|state| {
        let beta = &mut state["teams"]["beta"];
        beta["status"] = json!("shutdown");
        beta["leader_receiver"] = Value::Null;
        beta["agents"]["worker"]["status"] = json!("stopped");
    });
}

#[test]
fn promotion_skips_a_named_team_whose_last_running_member_stopped() {
    assert_promotion_changes_nothing_after(|state| {
        state["teams"]["beta"]["agents"]["worker"]["status"] = json!("stopped");
    });
}

#[test]
fn promotion_does_not_recreate_a_named_team_that_is_gone() {
    assert_promotion_changes_nothing_after(|state| {
        state["teams"].as_object_mut().unwrap().remove("beta");
    });
}

// ── RC-0406: takeover while a clean stop is under way ──

fn running_child(active: &str, status: &Value) -> Workspace {
    let mut child = team("child", "alive", "running");
    child["status"] = status.clone();
    Workspace::new(&document(
        active,
        &[
            ("parent", team("parent", "alive", "running")),
            ("child", child),
        ],
    ))
}

/// The view a scoped stop saves once its workers are confirmed gone.
fn stopped_view(workspace: &Workspace, stamped: bool) -> Value {
    let mut view = project_top_level_view(&workspace.load(), "child");
    for pointer in ["", "/teams/child"] {
        let row = view.pointer_mut(pointer).unwrap();
        row["agents"]["worker"]["status"] = json!("stopped");
        if stamped {
            row["status"] = json!("shutdown");
        }
    }
    view
}

fn stop_child(workspace: &Workspace, clean: bool, view: &Value) -> Result<(), StateError> {
    workspace.save(
        StateWriteIntent::ShutdownTeam {
            team_key: Some("child"),
            clean,
        },
        view,
    )
}

fn running_member(id: &str) -> Value {
    json!({"agent_id": id, "provider": "fake", "status": "running", "pane_id": format!("%{id}")})
}

/// Edit the child entry and, when the child is the active team, its top-level mirror.
fn edit_child(state: &mut Value, edit: impl Fn(&mut Value)) {
    edit(&mut state["teams"]["child"]);
    if state["active_team_key"] == "child" {
        edit(state);
    }
}

/// Every layout of a clean stop of a team prepared by `prepare` and overtaken by `change`: the
/// stop is refused, yet it keeps the confirmed worker stop, the lock-held binding and the
/// team's own status.
fn assert_conflicting_stop_keeps_the_team(
    prepare: impl Fn(&mut Value),
    change: impl Fn(&mut Value),
) {
    let mut failures = Vec::new();
    for active in ["child", "parent"] {
        for stamped in [true, false] {
            for (before, meanwhile) in [
                (json!("alive"), json!("alive")),
                (Value::Null, Value::Null),
                (json!("alive"), json!("degraded")),
            ] {
                let case = format!(
                    "active={active} caller_stamped={stamped} status={before}->{meanwhile}"
                );
                let workspace = running_child(active, &before);
                workspace.concurrently(|state| edit_child(state, &prepare));
                let view = stopped_view(&workspace, stamped);
                let latest = workspace.concurrently(|state| {
                    edit_child(state, |row| {
                        change(row);
                        row["status"] = meanwhile.clone();
                    });
                });
                let result = stop_child(&workspace, true, &view);
                let saved = workspace.load();
                let (child, held) = (&saved["teams"]["child"], &latest["teams"]["child"]);
                let mut check = |ok: bool, what: String| {
                    if !ok {
                        failures.push(format!("{case}: {what}"));
                    }
                };
                check(
                    matches!(&result, Err(StateError::SaveConflict(message))
                        if message.contains("shutdown receiver changed before release")),
                    format!("expected a save conflict, got {result:?}"),
                );
                check(
                    child["status"] == held["status"],
                    format!("team status became {}", child["status"]),
                );
                check(
                    saved["status"] == latest["status"],
                    format!("top-level status became {}", saved["status"]),
                );
                check(
                    child["agents"]["worker"]["status"] == "stopped",
                    format!("confirmed worker stop lost: {}", child["agents"]["worker"]),
                );
                for field in ["team_owner", "leader_receiver"] {
                    check(
                        child[field] == held[field],
                        format!("{field} became {}", child[field]),
                    );
                }
                check(
                    saved["teams"]["parent"] == latest["teams"]["parent"],
                    "the sibling team changed".to_owned(),
                );
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn takeover_during_stop_keeps_the_teams_own_status() {
    assert_conflicting_stop_keeps_the_team(
        |_| {},
        |row| {
            row["owner_epoch"] = json!(2);
            row["team_owner"] = binding("%next", 2);
            row["leader_receiver"] = binding("%next", 2);
        },
    );
}

#[test]
fn owner_only_change_during_stop_is_still_a_conflict() {
    assert_conflicting_stop_keeps_the_team(
        |_| {},
        |row| {
            row["owner_epoch"] = json!(2);
            row["team_owner"] = binding("%next", 2);
        },
    );
}

#[test]
fn receiver_only_change_during_stop_is_still_a_conflict() {
    assert_conflicting_stop_keeps_the_team(
        |_| {},
        |row| {
            row["leader_receiver"] = binding("%next", 2);
        },
    );
}

#[test]
fn member_left_running_by_the_stop_is_still_a_conflict() {
    assert_conflicting_stop_keeps_the_team(
        |row| row["agents"]["holdout"] = running_member("holdout"),
        |_| {},
    );
}

/// Which save conflict is reported here is left open: an older guard may refuse the whole write.
#[test]
fn member_started_during_the_stop_is_never_shut_down_with_the_team() {
    for active in ["child", "parent"] {
        for stamped in [true, false] {
            let case = format!("active={active} caller_stamped={stamped}");
            let workspace = running_child(active, &json!("alive"));
            let view = stopped_view(&workspace, stamped);
            let latest = workspace.concurrently(|state| {
                edit_child(state, |row| row["agents"]["late"] = running_member("late"));
            });
            let result = stop_child(&workspace, true, &view);
            assert!(
                matches!(result, Err(StateError::SaveConflict(_))),
                "{case}: a member is still running, got {result:?}"
            );
            let saved = workspace.load();
            let (child, held) = (&saved["teams"]["child"], &latest["teams"]["child"]);
            assert_eq!(child["status"], "alive", "{case}");
            assert_eq!(saved["status"], latest["status"], "{case}");
            assert_eq!(child["leader_receiver"], held["leader_receiver"], "{case}");
            assert_eq!(child["agents"]["late"], held["agents"]["late"], "{case}");
        }
    }
}

#[test]
fn unchanged_clean_stop_still_marks_shutdown_and_releases_the_receiver_control() {
    for active in ["child", "parent"] {
        for stamped in [true, false] {
            let workspace = running_child(active, &json!("alive"));
            let mut state = workspace.load();
            edit_child(&mut state, |row| {
                let receiver = &mut row["leader_receiver"];
                receiver["tmux_socket"] = json!("/tmp/m70w2.sock");
                receiver["binding_nonce"] = json!("nonce-1");
                receiver["pane_pid"] = json!(4242);
                receiver["pane_birth_identity"] = json!("birth-1");
            });
            workspace.write(&state);
            let before = workspace.load();
            let view = stopped_view(&workspace, stamped);
            stop_child(&workspace, true, &view).unwrap();
            let saved = workspace.load();
            let child = &saved["teams"]["child"];
            assert_eq!(child["status"], "shutdown", "{active} {stamped}");
            assert_eq!(child["agents"]["worker"]["status"], "stopped");
            assert!(child["leader_receiver"].is_null());
            for field in [
                "tmux_socket",
                "binding_nonce",
                "pane_pid",
                "pane_birth_identity",
            ] {
                assert_eq!(
                    child["team_owner"][field],
                    before["teams"]["child"]["leader_receiver"][field]
                );
            }
            let top = if active == "child" {
                "shutdown"
            } else {
                "alive"
            };
            assert_eq!(saved["status"], top, "{active} {stamped}");
            assert_eq!(saved["teams"]["parent"], before["teams"]["parent"]);
        }
    }
}

#[test]
fn identity_fields_missing_from_an_old_record_are_not_a_conflict_control() {
    let mut child = team("child", "alive", "running");
    for field in ["team_owner", "leader_receiver"] {
        child[field]
            .as_object_mut()
            .unwrap()
            .remove("leader_session_uuid");
    }
    let workspace = Workspace::new(&document("child", &[("child", child)]));
    let view = stopped_view(&workspace, true);
    stop_child(&workspace, true, &view).unwrap();
    let saved = workspace.load();
    assert_eq!(saved["teams"]["child"]["status"], "shutdown");
    assert!(saved["teams"]["child"]["leader_receiver"].is_null());
}

#[test]
fn unclean_stop_keeps_the_receiver_and_status_control() {
    let workspace = running_child("child", &json!("alive"));
    let before = workspace.load();
    stop_child(&workspace, false, &stopped_view(&workspace, false)).unwrap();
    let child = workspace.load()["teams"]["child"].clone();
    assert_eq!(child["status"], "alive");
    assert_eq!(child["agents"]["worker"]["status"], "stopped");
    assert_eq!(
        child["leader_receiver"],
        before["teams"]["child"]["leader_receiver"]
    );
}

/// Team `a`, led from `%0`, with one real worker pane in its own tmux session.
fn team_with_worker(rig: &Rig) -> String {
    rig.seed("canonical");
    success(&rig.claim("%0", true));
    let worker = rig.tmux(&[
        "new-session",
        "-d",
        "-s",
        "workers",
        "-n",
        "worker",
        "-P",
        "-F",
        "#{pane_id} #{pane_pid}",
        "-c",
        rig.ws.to_str().unwrap(),
        "sleep",
        "60",
    ]);
    let (pane, pid) = worker.split_once(' ').unwrap();
    let pid: u32 = pid.parse().unwrap();
    let birth = team_agent_contract::host::process::process_birth_identity(pid).unwrap();
    for (field, value) in [
        ("workspace", rig.ws.to_str().unwrap()),
        ("team", "a"),
        ("generation", "g1"),
    ] {
        let option = format!("@team_agent_owner_{field}");
        rig.tmux(&["set-option", "-t", "=workers:", &option, value]);
    }
    let mut state = rig.state();
    for view in ["", "/teams/a"] {
        let row = state.pointer_mut(view).unwrap();
        row["status"] = json!("alive");
        row["session_name"] = json!("workers");
        row["generation"] = json!("g1");
        row["tmux_socket"] = row["leader_receiver"]["tmux_socket"].clone();
        row["agents"] = json!({"worker": {
            "agent_id": "worker", "provider": "fake", "window": "worker", "status": "running",
            "owner_team_id": "a", "pane_id": pane, "pane_pid": pid, "pane_birth_identity": birth
        }});
    }
    fs::write(rig.state_path(), serde_json::to_vec(&state).unwrap()).unwrap();
    pane.to_owned()
}

/// Run a shipped command that names no team, from `pane`.
fn unscoped(rig: &Rig, pane: &str, args: &[&str]) -> Value {
    let mut argv = vec![env!("CARGO_BIN_EXE_team-agent")];
    argv.extend(args);
    let output = rig
        .team_cmd(pane, args[0])
        .env("PANE_TEST_ARGV", json!(argv).to_string())
        .output()
        .unwrap();
    assert!(output.status.success(), "{args:?}: {output:?}");
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn stop_command_overtaken_by_a_claim_leaves_the_team_to_its_new_leader() {
    let rig = Rig::new();
    let worker = team_with_worker(&rig);
    let next = rig.open_pane(false, "next");
    // The stop has read the state and is about to close the worker session.
    let mut stop = Gate::stop(&rig, "%0");
    stop.reached();
    success(&rig.claim(&next, true));
    let status = rig.state()["teams"]["a"]["status"].clone();
    let output = stop.finish();

    let receipt: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(!output.status.success(), "{receipt}");
    assert_eq!(receipt["status"], "partial", "{receipt}");
    assert_eq!(
        receipt["effects"][0]["effects"]["worker_seats_stopped"],
        json!(["worker"])
    );
    assert!(!receipt["last_confirmed_effect"].is_null(), "{receipt}");
    let panes = rig.tmux(&["list-panes", "-a", "-F", "#{pane_id}"]);
    assert!(!panes.lines().any(|pane| pane == worker));

    let saved = rig.state();
    let team = &saved["teams"]["a"];
    assert_eq!(team["agents"]["worker"]["status"], "stopped");
    assert_eq!(team["leader_receiver"]["pane_id"], next);
    assert_eq!(team["team_owner"]["pane_id"], next);
    assert_eq!(
        team["status"], status,
        "the refused stop marked the new leader's team"
    );
    assert_eq!(saved["status"], status, "top-level mirror");

    let workspace = rig.ws.to_str().unwrap();
    let leaders = unscoped(
        &rig,
        &next,
        &["leaders", "--workspace", workspace, "--json"],
    );
    let rows = leaders["leaders"].as_array().unwrap();
    assert!(
        rows.iter().any(|row| row["team_key"] == "a"
            && row["pane_id"] == *next
            && row["status"] == "LIVE"),
        "the new leader is not listed under its team: {leaders}"
    );
    unscoped(
        &rig,
        &next,
        &["claim-leader", "--workspace", workspace, "--json"],
    );
    let after = rig.state();
    let teams: Vec<_> = after["teams"].as_object().unwrap().keys().collect();
    assert_eq!(teams, ["a", "b"], "claiming again created another team");
    assert_eq!(after["teams"]["a"]["leader_receiver"]["pane_id"], next);
}
