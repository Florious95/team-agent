//! M70 Wave 4: a team restart that cannot finish ends nobody, and a leftover roster entry does not
//! keep a team from starting.
//!
//! RC-1712 (restart builds each replacement before retiring the live session): every step that can
//! abort the restart comes before the first original pane is retired. An abort exits 1, closes only
//! the panes this restart opened and puts rows, session owner mark and generation back. Once
//! retiring has begun nothing is undone: a seat that cannot be retired cleanly is reported in
//! "failed_agents" with phase "retire" and the other seats carry on.
//! RC-1561 (whole-team start of an existing team): a saved roster entry with neither a runtime row
//! nor a role source is skipped as "spec_only". If the role source still defines the seat, the plan
//! is refused with two complete commands.
//!
//! Everything goes through the shipped binary and real tmux panes. Faults are injected only from
//! outside: by the tmux command found on PATH, by file permissions, or by editing the state file.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

// R6 real-machine isolation: Rig::team_cmd calls env_clear, so no caller identity (including
// TEAM_AGENT_WORKSPACE) is inherited. Every command runs with a private HOME, workspace, state file
// and TMUX socket below the rig's own temporary root. Crew stops its workers' private tmux server on
// drop; Rig then stops its own server and removes the root.
#[path = "fixtures/wp_t4/rig.rs"]
mod rig;

use rig::Rig;
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    fs,
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    process::{Command, Output},
    time::{Duration, Instant},
};

const BIN: &str = env!("CARGO_BIN_EXE_team-agent");
const TEAM: &str = "crew";

// ── fixture ──

/// The tmux command on PATH. It sources "before" and "after" from the rig's root, when present,
/// around the real command. "released" gets one line per replacement that was let go.
const TMUX: &str = r#"#!/bin/sh
root='@ROOT@'
sock= verb=${1:-}
if [ "$verb" = -S ]; then sock=$2 verb=$3; fi
for last in "$@"; do :; done
tm() { "$REAL_TMUX" -S "$sock" "$@"; }
if [ -f "$root/before" ]; then . "$root/before"; fi
"$REAL_TMUX" "$@"
code=$?
case " $* " in *" wait-for -S "*) echo x >> "$root/released";; esac
if [ -f "$root/after" ]; then . "$root/after"; fi
exit "$code"
"#;

/// Shell condition: both replacements are running, so only the team-wide steps are left.
const BOTH_RELEASED: &str = r#"[ "$(grep -c x "$root/released" 2>/dev/null)" = 2 ]"#;

/// A started team of fake-provider seats, each in its own pane of a private tmux server.
struct Crew {
    rig: Rig,
    socket: String,
}

/// What an aborted restart must leave as it was. Panes map a live pane to its window and process.
#[derive(Debug, PartialEq)]
struct Before {
    panes: BTreeMap<String, String>,
    rows: Value,
    generation: Value,
    owner: Vec<String>,
}

impl Crew {
    fn start(seats: &[&str]) -> Self {
        let rig = Rig::new();
        let source = rig.ws.join(TEAM);
        fs::create_dir_all(source.join("agents")).unwrap();
        fs::write(
            source.join("TEAM.md"),
            "---\nname: crew\nobjective: Restart safely.\nprovider: fake\n---\n\nTeam.\n",
        )
        .unwrap();
        for seat in seats {
            fs::write(
                source.join(format!("agents/{seat}.md")),
                format!("---\nname: {seat}\nrole: {seat}\nprovider: fake\ntools:\n  - mcp_team\n---\n\n{seat}.\n"),
            )
            .unwrap();
        }
        let mut crew = Self {
            rig,
            socket: String::new(),
        };
        let started = crew.run(&["start", "--from", source.to_str().unwrap()]);
        crew.socket = crew.rig.state()["tmux_socket"].as_str().unwrap().to_owned();
        assert_eq!(
            started.status.code(),
            Some(0),
            "FIXTURE: {}",
            text(&started)
        );
        assert!(crew.socket.starts_with(crew.rig.root.to_str().unwrap()));
        assert_eq!(crew.live().len(), seats.len(), "FIXTURE: one pane per seat");
        let shim = TMUX.replace("@ROOT@", crew.rig.root.to_str().unwrap());
        fs::write(crew.rig.root.join("bin/tmux"), shim).unwrap();
        crew
    }

    /// Run the CLI from the leader's pane, for this workspace and team.
    fn run(&self, args: &[&str]) -> Output {
        let scope = ["--workspace", self.workspace(), "--team", TEAM, "--json"];
        self.exec(&[args, &scope].concat())
    }

    fn exec(&self, args: &[&str]) -> Output {
        let argv: Vec<_> = std::iter::once(BIN).chain(args.iter().copied()).collect();
        self.rig
            .team_cmd("%0", "")
            .env("PANE_TEST_ARGV", json!(argv).to_string())
            .output()
            .unwrap()
    }

    fn workspace(&self) -> &str {
        self.rig.ws.to_str().unwrap()
    }

    /// The real tmux on the workers' server; empty when that server is gone.
    fn tmux(&self, args: &[&str]) -> String {
        let output = Command::new("tmux")
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("LC_ALL", "C")
            .args(["-S", &self.socket])
            .args(args)
            .output()
            .unwrap();
        String::from_utf8(output.stdout)
            .unwrap()
            .trim_end()
            .to_owned()
    }

    fn live(&self) -> BTreeMap<String, String> {
        let format = "#{pane_dead} #{pane_id} #{window_name} #{pane_pid}";
        self.tmux(&["list-panes", "-a", "-F", format])
            .lines()
            .filter_map(|line| line.strip_prefix("0 ")?.split_once(' '))
            .map(|(pane, rest)| (pane.to_owned(), rest.to_owned()))
            .collect()
    }

    fn row(&self, seat: &str) -> Value {
        self.rig.state()["teams"][TEAM]["agents"][seat].clone()
    }

    fn pane(&self, seat: &str) -> String {
        self.row(seat)["pane_id"].as_str().unwrap().to_owned()
    }

    fn owner(&self) -> Vec<String> {
        let session = self.rig.state()["session_name"]
            .as_str()
            .unwrap()
            .to_owned();
        ["workspace", "team", "generation"]
            .iter()
            .map(|field| {
                let option = format!("@team_agent_owner_{field}");
                self.tmux(&[
                    "show-options",
                    "-qv",
                    "-t",
                    &format!("={session}:"),
                    &option,
                ])
            })
            .collect()
    }

    fn before(&self) -> Before {
        let team = self.rig.state()["teams"][TEAM].clone();
        Before {
            panes: self.live(),
            rows: team["agents"].clone(),
            generation: team["generation"].clone(),
            owner: self.owner(),
        }
    }

    /// Open one more pane in the seat's window, as a user would.
    fn split(&self, seat: &str) -> String {
        let pane = self.pane(seat);
        let format = ["-P", "-F", "#{pane_id}"];
        let split = [
            &["split-window", "-d", "-t", &pane][..],
            &format,
            &["sleep", "600"],
        ]
        .concat();
        let extra = self.tmux(&split);
        assert!(extra.starts_with('%'), "FIXTURE: extra pane {extra:?}");
        extra
    }

    fn hook(&self, name: &str, script: &str) {
        fs::write(self.rig.root.join(name), script).unwrap();
    }

    fn marker(&self, name: &str) -> bool {
        self.rig.root.join(name).exists()
    }

    /// Edit the team's entry and its top-level copy in the state file.
    fn edit_state(&self, edit: impl Fn(&mut Value)) {
        let mut state = self.rig.state();
        edit(&mut state);
        edit(&mut state["teams"][TEAM]);
        fs::write(
            self.rig.state_path(),
            serde_json::to_vec_pretty(&state).unwrap(),
        )
        .unwrap();
    }

    fn spec(&self) -> String {
        let path = self.rig.ws.join(".team/runtime/crew/team.spec.yaml");
        fs::read_to_string(path).unwrap()
    }

    fn runtime(&self) -> PathBuf {
        self.rig.ws.join(".team/runtime")
    }
}

impl Drop for Crew {
    fn drop(&mut self) {
        let _ = fs::set_permissions(self.runtime(), fs::Permissions::from_mode(0o755));
        if !self.socket.is_empty() {
            self.tmux(&["kill-server"]);
        }
    }
}

fn text(output: &Output) -> String {
    format!(
        "exit={:?} {}{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn receipt(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("no JSON receipt ({error}): {}", text(output)))
}

// ── RC-1712: nothing is retired until nothing can abort the restart any more ──

const RESTART: [&str; 4] = ["team", "restart", "--session", "auto"];
const FROZEN_RESTART: [&str; 2] = ["restart", "--allow-fresh"];

/// The restart was aborted: exactly the panes from before (plus "extra") run, with their processes.
fn assert_aborted(crew: &Crew, before: &Before, output: &Output, extra: &[String]) {
    let mut live = crew.live();
    for pane in extra {
        assert!(
            live.remove(pane).is_some(),
            "the restart closed {pane}, which it did not open: {}",
            text(output)
        );
    }
    assert_eq!(
        live,
        before.panes,
        "every original, and nothing else, must still run: {}",
        text(output)
    );
    assert_eq!(output.status.code(), Some(1), "{}", text(output));
    assert_eq!(receipt(output)["ok"], false, "{}", text(output));
}

fn assert_restored(crew: &Crew, before: &Before, output: &Output) {
    let now = crew.before();
    assert_eq!(now.rows, before.rows, "rows: {}", text(output));
    assert_eq!(
        now.generation,
        before.generation,
        "generation: {}",
        text(output)
    );
    assert_eq!(
        now.owner,
        before.owner,
        "session owner mark: {}",
        text(output)
    );
}

/// Every seat runs in one new pane, and its row names that pane.
fn assert_replaced(crew: &Crew, before: &Before, output: &Output) {
    let live = crew.live();
    assert_eq!(
        live.len(),
        before.panes.len(),
        "one pane per seat: {live:?} {}",
        text(output)
    );
    for seat in ["alpha", "beta"] {
        let pane = crew.pane(seat);
        assert!(live.contains_key(&pane), "{seat} {pane}: {live:?}");
        assert!(!before.panes.contains_key(&pane), "{seat} was not replaced");
    }
}

#[test]
fn a_restart_that_can_finish_replaces_every_seat_control() {
    for form in [&RESTART[..], &FROZEN_RESTART] {
        let crew = Crew::start(&["alpha", "beta"]);
        let before = crew.before();
        let output = crew.run(form);
        assert_eq!(output.status.code(), Some(0), "{}", text(&output));
        assert_replaced(&crew, &before, &output);
    }
}

/// When the first original is closed, the saved rows and the owner mark already describe the
/// replacements, also for a legacy team whose state carries no generation.
#[test]
fn rows_and_owner_mark_are_saved_before_the_first_original_is_retired_control() {
    let crew = Crew::start(&["alpha", "beta"]);
    mark_differs_from_legacy_state(&crew);
    let before = crew.before();
    let state = crew.rig.state_path();
    crew.hook(
        "before",
        &format!(
            r#"if [ "$verb" = kill-pane ] && [ ! -f "$root/saved.json" ]; then
cp '{}' "$root/saved.json"
tm show-options -qv -t '={}:' @team_agent_owner_generation > "$root/saved.mark"
fi"#,
            state.display(),
            crew.rig.state()["session_name"].as_str().unwrap()
        ),
    );
    let output = crew.run(&FROZEN_RESTART);
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    assert_replaced(&crew, &before, &output);
    let saved: Value =
        serde_json::from_slice(&fs::read(crew.rig.root.join("saved.json")).unwrap()).unwrap();
    let mark = fs::read_to_string(crew.rig.root.join("saved.mark")).unwrap();
    let team = &saved["teams"][TEAM];
    assert_eq!(team["generation"], mark.trim_end());
    for seat in ["alpha", "beta"] {
        assert_eq!(team["agents"][seat]["pane_id"], crew.pane(seat), "{seat}");
    }
}

#[test]
fn an_extra_pane_in_one_window_ends_no_original() {
    // The other seat is healthy in both cases, before and after the affected one in plan order.
    for (form, seat) in [(&RESTART[..], "beta"), (&FROZEN_RESTART, "alpha")] {
        let crew = Crew::start(&["alpha", "beta"]);
        let extra = crew.split(seat);
        let before = crew.before();
        let output = crew.run(form);
        assert_aborted(&crew, &before, &output, &[]);
        assert_restored(&crew, &before, &output);
        let error = text(&output);
        for named in [seat.to_owned(), extra, crew.pane(seat)] {
            assert!(
                error.contains(&named),
                "the error must name {named}: {error}"
            );
        }
    }
}

#[test]
fn after_the_extra_pane_is_closed_the_restart_succeeds() {
    let crew = Crew::start(&["alpha", "beta"]);
    let originals = crew.before();
    let extra = crew.split("alpha");
    let refused = crew.run(&RESTART);
    crew.tmux(&["kill-pane", "-t", &extra]);
    assert_aborted(&crew, &originals, &refused, &[]);
    let output = crew.run(&RESTART);
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    assert_replaced(&crew, &originals, &output);
}

#[test]
fn members_still_receive_messages_after_an_aborted_restart() {
    let crew = Crew::start(&["alpha", "beta"]);
    crew.split("alpha");
    crew.run(&RESTART);
    for seat in ["alpha", "beta"] {
        assert_delivered(&crew, seat);
    }
}

#[test]
fn members_receive_messages_without_a_restart_control() {
    let crew = Crew::start(&["alpha", "beta"]);
    assert_delivered(&crew, "alpha");
}

/// The message reaches the terminal the seat's row names.
fn assert_delivered(crew: &Crew, seat: &str) {
    let word = format!("w4-hello-{seat}");
    let output = crew.run(&["send", seat, &word]);
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    let (pane, deadline) = (crew.pane(seat), Instant::now() + Duration::from_secs(15));
    loop {
        let screen = crew.tmux(&["capture-pane", "-p", "-J", "-S", "-200", "-t", &pane]);
        if screen.contains(&word) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{seat} never showed {word}: {screen:?} {}",
            text(&output)
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The extra pane appears while the replacements are being built.
#[test]
fn an_extra_pane_opened_during_the_restart_is_left_open() {
    let crew = Crew::start(&["alpha", "beta"]);
    let before = crew.before();
    crew.hook(
        "after",
        &format!(
            r#"if {BOTH_RELEASED} && mkdir "$root/once" 2>/dev/null; then
tm split-window -d -t '{}' -P -F '#{{pane_id}}' sleep 600 > "$root/extra"
fi"#,
            crew.pane("alpha")
        ),
    );
    let output = crew.run(&RESTART);
    let extra = fs::read_to_string(crew.rig.root.join("extra")).expect("FIXTURE: extra pane");
    let extra = extra.trim_end().to_owned();
    assert_aborted(&crew, &before, &output, std::slice::from_ref(&extra));
    assert_restored(&crew, &before, &output);
    assert!(
        text(&output).contains(&extra),
        "the error must name {extra}: {}",
        text(&output)
    );
}

/// A legacy team: its state has no generation, and its session carries an older mark. The planner of
/// the canonical command refuses such a team, so these tests use the frozen command.
fn mark_differs_from_legacy_state(crew: &Crew) {
    crew.edit_state(|team| {
        team.as_object_mut().unwrap().remove("generation");
    });
    let session = crew.rig.state()["session_name"]
        .as_str()
        .unwrap()
        .to_owned();
    let target = format!("={session}:");
    crew.tmux(&[
        "set-option",
        "-t",
        &target,
        "@team_agent_owner_generation",
        "older",
    ]);
    assert_eq!(crew.owner()[2], "older", "FIXTURE");
}

#[test]
fn an_aborted_restart_puts_the_session_owner_mark_back() {
    let crew = Crew::start(&["alpha", "beta"]);
    mark_differs_from_legacy_state(&crew);
    crew.split("beta");
    let before = crew.before();
    let output = crew.run(&FROZEN_RESTART);
    assert_restored(&crew, &before, &output);
    assert_aborted(&crew, &before, &output, &[]);
}

#[test]
fn a_session_owner_mark_that_cannot_be_written_ends_no_original_control() {
    let crew = Crew::start(&["alpha", "beta"]);
    let before = crew.before();
    crew.hook(
        "before",
        r#"case "$verb $*" in "set-option "*@team_agent_owner_generation*)
touch "$root/refused"; echo 'owner mark refused' >&2; exit 1;; esac"#,
    );
    let output = crew.run(&RESTART);
    assert!(
        crew.marker("refused"),
        "FIXTURE: the fault did not fire: {}",
        text(&output)
    );
    assert_aborted(&crew, &before, &output, &[]);
    assert_restored(&crew, &before, &output);
}

/// From the first tmux command after both replacements were released, the state file cannot be
/// replaced. With "until_cleanup" that ends when the first replacement is closed.
fn state_cannot_be_saved(crew: &Crew, until_cleanup: bool) {
    let runtime = crew.runtime();
    let runtime = runtime.display();
    let mut script = format!(
        r#"if {BOTH_RELEASED} && mkdir "$root/locked" 2>/dev/null; then chmod 555 '{runtime}'; fi
"#
    );
    if until_cleanup {
        script += &format!(
            r#"case "$verb $last" in 'kill-pane {}'|'kill-pane {}') ;; 'kill-pane '*) chmod 755 '{runtime}';; esac
"#,
            crew.pane("alpha"),
            crew.pane("beta")
        );
    }
    crew.hook("before", &script);
}

#[test]
fn rows_that_cannot_be_saved_end_no_original() {
    let crew = Crew::start(&["alpha", "beta"]);
    let before = crew.before();
    state_cannot_be_saved(&crew, true);
    let output = crew.run(&RESTART);
    assert!(
        crew.marker("locked"),
        "FIXTURE: the fault did not fire: {}",
        text(&output)
    );
    assert_aborted(&crew, &before, &output, &[]);
    assert_restored(&crew, &before, &output);
}

/// The rows cannot be put back either: the write error is the answer, and the originals still run.
#[test]
fn rows_that_cannot_be_put_back_end_no_original() {
    let crew = Crew::start(&["alpha", "beta"]);
    let before = crew.before();
    state_cannot_be_saved(&crew, false);
    let output = crew.run(&RESTART);
    assert!(
        crew.marker("locked"),
        "FIXTURE: the fault did not fire: {}",
        text(&output)
    );
    assert_aborted(&crew, &before, &output, &[]);
    assert!(
        text(&output).contains("ermission denied"),
        "{}",
        text(&output)
    );
}

/// Another team's record, not stopped, claims beta's process under a different birth, so closing
/// beta's pane is not proven safe. (On a stopped record that claim would not count.) That must be
/// found out before alpha is retired.
#[test]
fn an_original_that_is_unsafe_to_retire_ends_no_other_original() {
    let crew = Crew::start(&["alpha", "beta"]);
    let another_birth =
        team_agent_contract::host::process::process_birth_identity(std::process::id()).unwrap();
    let mut state = crew.rig.state();
    state["teams"]["other"] = json!({
        "team_key": "other", "session_name": "other", "status": "shutdown", "tasks": [],
        "agents": {"worker": {
            "agent_id": "worker", "provider": "fake", "status": "running", "window": "worker",
            "pane_pid": crew.row("beta")["pane_pid"], "pane_birth_identity": another_birth,
        }},
    });
    fs::write(
        crew.rig.state_path(),
        serde_json::to_vec_pretty(&state).unwrap(),
    )
    .unwrap();
    let before = crew.before();
    let output = crew.run(&RESTART);
    assert_aborted(&crew, &before, &output, &[]);
    assert_restored(&crew, &before, &output);
}

/// Alpha failed to retire; beta was retired as usual, and both replacements were kept.
fn assert_only_alpha_failed_to_retire(crew: &Crew, before: &Before, output: &Output) -> String {
    let live = crew.live();
    for seat in ["alpha", "beta"] {
        let pane = crew.pane(seat);
        assert!(
            live.contains_key(&pane),
            "{seat}'s row names {pane}, which is gone: {live:?} {}",
            text(output)
        );
        assert!(
            !before.panes.contains_key(&pane),
            "{seat}'s row went back to the original: {}",
            text(output)
        );
    }
    let old = before.rows["beta"]["pane_id"].as_str().unwrap();
    assert!(
        !live.contains_key(old),
        "beta must still be retired: {}",
        text(output)
    );
    assert_eq!(output.status.code(), Some(1), "{}", text(output));
    let value = receipt(output);
    assert_eq!(value["ok"], false, "{value}");
    let failed = value["failed_agents"]
        .as_array()
        .unwrap_or_else(|| panic!("no failed_agents: {value}"));
    assert_eq!(failed.len(), 1, "{value}");
    assert_eq!(failed[0]["agent_id"], "alpha", "{value}");
    assert_eq!(failed[0]["phase"], "retire", "{value}");
    failed[0]["error"].as_str().unwrap().to_owned()
}

#[test]
fn an_original_that_cannot_be_closed_is_reported_and_nothing_is_undone() {
    let crew = Crew::start(&["alpha", "beta"]);
    let before = crew.before();
    let old = crew.pane("alpha");
    let refuse = r#"if [ "$verb $last" = 'kill-pane @OLD@' ]; then
echo 'kill refused' >&2; exit 1; fi"#;
    crew.hook("before", &refuse.replace("@OLD@", &old));
    let output = crew.run(&FROZEN_RESTART);
    let error = assert_only_alpha_failed_to_retire(&crew, &before, &output);
    assert!(
        error.contains(&old),
        "the error must name the live pane {old}: {error}"
    );
    assert!(crew.live().contains_key(&old));
}

/// Another pane appears in alpha's window just after its original was closed.
#[test]
fn a_seat_left_with_two_panes_is_reported_and_nothing_is_undone() {
    let crew = Crew::start(&["alpha", "beta"]);
    let before = crew.before();
    let split = r#"if [ "$verb $last" = 'kill-pane @OLD@' ]; then
new=$(tm list-panes -a -F '#{window_name} #{pane_id}' | sed -n 's/^alpha //p' | head -1)
tm split-window -d -t "$new" -P -F '#{pane_id}' sleep 600 > "$root/extra"
fi"#;
    crew.hook("after", &split.replace("@OLD@", &crew.pane("alpha")));
    let output = crew.run(&FROZEN_RESTART);
    let extra = fs::read_to_string(crew.rig.root.join("extra")).expect("FIXTURE: extra pane");
    let error = assert_only_alpha_failed_to_retire(&crew, &before, &output);
    for pane in [extra.trim_end(), &crew.pane("alpha")] {
        assert!(
            error.contains(pane),
            "the error must name the live pane {pane}: {error}"
        );
        assert!(crew.live().contains_key(pane), "{pane}");
    }
}

// ── RC-1561: a roster entry that never became a member ──

/// "ghost" is in the saved roster but has no runtime row; its role file exists only if "with_role".
/// The rest of the team runs, or was stopped as a whole.
fn leftover(running: bool, with_role: bool) -> Crew {
    let crew = Crew::start(&["alpha", "beta", "ghost"]);
    if running {
        crew.tmux(&["kill-pane", "-t", &crew.pane("ghost")]);
    } else {
        let output = crew.run(&["stop"]);
        assert_eq!(output.status.code(), Some(0), "FIXTURE: {}", text(&output));
    }
    crew.edit_state(|team| {
        team["agents"].as_object_mut().unwrap().remove("ghost");
    });
    if !with_role {
        fs::remove_file(crew.rig.ws.join("crew/agents/ghost.md")).unwrap();
    }
    assert!(crew.spec().contains(r#"- id: "ghost""#), "FIXTURE");
    crew
}

fn assert_ghost_skipped(output: &Output) -> Value {
    let value = receipt(output);
    let skipped = value["skipped"].as_array().cloned().unwrap_or_default();
    let ghost: Vec<_> = skipped
        .iter()
        .filter(|seat| seat["agent"] == "ghost")
        .collect();
    assert_eq!(ghost.len(), 1, "ghost must be skipped once: {value}");
    assert_eq!(ghost[0]["reason"], "spec_only", "{value}");
    value
}

fn started(value: &Value) -> Vec<&str> {
    let steps = value["steps"].as_array().unwrap().iter();
    steps.filter_map(|step| step["agent"].as_str()).collect()
}

fn assert_no_ghost(crew: &Crew) {
    assert!(crew.row("ghost").is_null(), "{}", crew.row("ghost"));
    let live = crew.live();
    assert!(
        !live.values().any(|pane| pane.starts_with("ghost ")),
        "{live:?}"
    );
}

#[test]
fn a_leftover_entry_does_not_keep_the_team_from_starting() {
    let crew = leftover(false, false);
    let spec = crew.spec();
    let output = crew.run(&["start"]);
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    let value = assert_ghost_skipped(&output);
    assert_eq!(started(&value), ["alpha", "beta"], "{value}");
    assert_eq!(crew.live().len(), 2, "{value}");
    assert_eq!(crew.row("alpha")["status"], "running");
    assert_eq!(crew.row("beta")["status"], "running");
    assert_no_ghost(&crew);
    assert_eq!(crew.spec(), spec, "the start must not rewrite the roster");
}

#[test]
fn a_dry_run_shows_the_leftover_entry_as_skipped() {
    let crew = leftover(false, false);
    let (spec, state) = (crew.spec(), crew.rig.state());
    let output = crew.run(&["start", "--dry-run"]);
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    let value = assert_ghost_skipped(&output);
    assert_eq!(started(&value), ["alpha", "beta"], "{value}");
    assert_eq!(crew.live().len(), 0, "{value}");
    assert_eq!((crew.spec(), crew.rig.state()), (spec, state));
}

#[test]
fn a_leftover_entry_does_not_keep_the_team_from_restarting() {
    let crew = leftover(true, false);
    let before = crew.before();
    let output = crew.run(&RESTART);
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    assert_ghost_skipped(&output);
    assert_replaced(&crew, &before, &output);
    assert_no_ghost(&crew);
}

#[test]
fn a_restart_dry_run_shows_the_leftover_entry_as_skipped() {
    let crew = leftover(true, false);
    let (spec, before) = (crew.spec(), crew.before());
    let output = crew.run(&["team", "restart", "--session", "auto", "--dry-run"]);
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    assert_ghost_skipped(&output);
    assert_eq!((crew.spec(), crew.before()), (spec, before));
}

#[test]
fn a_leftover_entry_alone_is_nothing_to_start() {
    let crew = leftover(true, false);
    for seat in ["alpha", "beta"] {
        let output = crew.run(&["stop", seat]);
        assert_eq!(output.status.code(), Some(0), "FIXTURE: {}", text(&output));
    }
    let output = crew.run(&["start"]);
    assert_eq!(output.status.code(), Some(1), "{}", text(&output));
    let value = assert_ghost_skipped(&output);
    assert_eq!(value["status"], "no_eligible_agents", "{value}");
    assert_eq!(crew.live().len(), 0, "{value}");
}

/// The team-agent commands printed in the refusal, as argument lists without the prose around them.
fn printed_commands(output: &Output) -> Vec<Vec<String>> {
    let value = receipt(output);
    let error = value["error"]
        .as_str()
        .unwrap_or_else(|| panic!("no error: {value}"));
    assert!(
        error.contains("SpecOnly ghost: state/spec mismatch"),
        "{error}"
    );
    let commands = error.split("team-agent ").skip(1);
    commands
        .map(|rest| {
            let end = rest.find(['\n', '`', ';']).unwrap_or(rest.len());
            let mut command: Vec<String> = Vec::new();
            for word in rest[..end].split_whitespace() {
                let word = word.trim_matches(['\'', '"', ',', '.', ')']);
                let last = command.last().map(String::as_str);
                let is_value = matches!(last, Some("--workspace" | "--team"));
                let in_subject = !command.iter().any(|word| word.starts_with("--"));
                if !(is_value || in_subject || word.starts_with("--")) {
                    break;
                }
                command.push(word.to_owned());
            }
            command
        })
        .collect()
}

/// The command names its subject first and carries exactly these flags, in any order.
fn assert_command(crew: &Crew, command: &[String], subject: &[&str], flags: &[&str]) {
    assert!(
        command.starts_with(
            &subject
                .iter()
                .map(|word| word.to_string())
                .collect::<Vec<_>>()
        ),
        "{command:?}"
    );
    for (flag, value) in [("--workspace", crew.workspace()), ("--team", TEAM)] {
        assert!(
            command
                .windows(2)
                .any(|pair| pair[0] == flag && pair[1] == value),
            "{flag} {value}: {command:?}"
        );
    }
    for flag in flags {
        assert!(
            command.iter().any(|word| word == flag),
            "{flag}: {command:?}"
        );
    }
}

fn refused_with_commands(crew: &Crew, args: &[&str]) -> [Vec<String>; 2] {
    let (spec, before) = (crew.spec(), crew.before());
    let output = crew.run(args);
    assert_eq!(output.status.code(), Some(1), "{}", text(&output));
    let commands = printed_commands(&output);
    assert_eq!(
        (crew.spec(), crew.before()),
        (spec, before),
        "a refused plan has no effect"
    );
    let [start, remove]: [Vec<String>; 2] = commands
        .try_into()
        .unwrap_or_else(|other| panic!("expected two commands, got {other:?}: {}", text(&output)));
    assert_command(crew, &start, &["start", "ghost"], &[]);
    assert_command(
        crew,
        &remove,
        &["agent", "remove", "ghost"],
        &["--from-spec", "--confirm"],
    );
    [start, remove]
}

#[test]
fn an_entry_whose_role_still_exists_refuses_the_plan_and_prints_two_commands() {
    let crew = leftover(false, true);
    refused_with_commands(&crew, &["start"]);
    refused_with_commands(&crew, &["start", "--dry-run"]);
    let crew = leftover(true, true);
    refused_with_commands(&crew, &RESTART);
}

#[test]
fn either_printed_command_lets_the_team_start_again() {
    for choice in [0, 1] {
        let crew = leftover(false, true);
        let command = &refused_with_commands(&crew, &["start"])[choice];
        assert_unblocked_by(
            &crew,
            &command.iter().map(String::as_str).collect::<Vec<_>>(),
        );
    }
}

#[test]
fn the_two_recovery_commands_unblock_the_team_control() {
    for command in [
        &["start", "ghost"][..],
        &["agent", "remove", "ghost", "--from-spec", "--confirm"],
    ] {
        let crew = leftover(false, true);
        let scope = ["--workspace", crew.workspace(), "--team", TEAM];
        assert_unblocked_by(&crew, &[command, &scope].concat());
    }
}

fn assert_unblocked_by(crew: &Crew, command: &[&str]) {
    let output = crew.exec(command);
    assert_eq!(
        output.status.code(),
        Some(0),
        "{command:?}: {}",
        text(&output)
    );
    let output = crew.run(&["start"]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "after {command:?}: {}",
        text(&output)
    );
    let seats = if command[0] == "start" { 3 } else { 2 };
    assert_eq!(
        crew.live().len(),
        seats,
        "after {command:?}: {}",
        text(&output)
    );
}
