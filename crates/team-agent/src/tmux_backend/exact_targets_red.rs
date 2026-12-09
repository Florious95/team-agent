//! Issue #580 RED: tmux session and window targets are exact.
//!
//! Every case runs on its own private tmux server. Two team sessions whose
//! names share a prefix (`team-x-crew` and `team-x-crew2`) and two seat windows
//! whose names share a prefix (`c1` and `c10`) model sibling teams and seats.
//! A call aimed at an absent session or window must never reach the sibling
//! whose name extends it. The assertions read the physical server only, so any
//! exact spelling (`=<session>:`, a `$ID`, a window `@N` or pane `%N`) passes.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::TmuxBackend;
use crate::transport::{PaneId, SessionName, Target, Transport, WindowName};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

const CREW: &str = "team-x-crew";
const CREW2: &str = "team-x-crew2";
static NEXT: AtomicUsize = AtomicUsize::new(0);

struct Server {
    socket: PathBuf,
}

impl Server {
    /// Start one private server holding `sessions`, each with one window.
    fn start(sessions: &[(&str, &str)]) -> Self {
        let socket = std::env::temp_dir().join(format!(
            "u10-{}-{}.sock",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let server = Self { socket };
        for (index, (session, window)) in sessions.iter().enumerate() {
            let mut args = if index == 0 { vec!["-f", "/dev/null"] } else { Vec::new() };
            args.extend(["new-session", "-d", "-s", session, "-n", window, "exec sleep 600"]);
            server.ok(&args);
        }
        server
    }

    fn tmux(&self, args: &[&str]) -> Output {
        Command::new("tmux")
            .arg("-S")
            .arg(&self.socket)
            .args(args)
            .env_remove("TMUX")
            .env_remove("TMUX_PANE")
            .output()
            .expect("run tmux")
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.tmux(args);
        assert!(out.status.success(), "tmux {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn lines(&self, args: &[&str]) -> Vec<String> {
        let out = self.tmux(args);
        if !out.status.success() {
            return Vec::new();
        }
        let mut lines: Vec<String> =
            String::from_utf8_lossy(&out.stdout).lines().map(str::to_string).collect();
        lines.sort();
        lines
    }

    fn backend(&self) -> TmuxBackend {
        TmuxBackend::for_tmux_endpoint(self.socket.to_str().expect("socket UTF8"))
    }

    fn sessions(&self) -> Vec<String> {
        self.lines(&["list-sessions", "-F", "#{session_name}"])
    }

    fn windows(&self, session: &str) -> Vec<String> {
        self.lines(&["list-windows", "-t", &format!("={session}:"), "-F", "#{window_name}"])
    }

    fn window_id(&self, session: &str, window: &str) -> String {
        self.lines(&["list-windows", "-t", &format!("={session}:"), "-F", "#{window_id} #{window_name}"])
            .into_iter()
            .find_map(|line| line.strip_suffix(&format!(" {window}")).map(str::to_string))
            .unwrap_or_else(|| panic!("window {session}:{window} missing: {:?}", self.windows(session)))
    }

    fn panes_in(&self, session: &str, window: &str) -> usize {
        let id = self.window_id(session, window);
        self.lines(&["list-panes", "-t", &id, "-F", "#{pane_id}"]).len()
    }

    fn window_option(&self, session: &str, window: &str, option: &str) -> String {
        let id = self.window_id(session, window);
        self.lines(&["show-options", "-w", "-t", &id, "-qv", option]).join("")
    }

    /// Record whether any `new-window` succeeded on this server.
    fn watch_new_windows(&self) {
        self.ok(&["set-hook", "-g", "after-new-window", "set-option -g @u10_new_window yes"]);
    }

    fn new_window_happened(&self) -> bool {
        self.lines(&["show-options", "-gqv", "@u10_new_window"]).join("") == "yes"
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.tmux(&["kill-server"]);
        let _ = std::fs::remove_file(&self.socket);
    }
}

fn session(name: &str) -> SessionName {
    SessionName::new(name)
}

fn window(name: &str) -> WindowName {
    WindowName::new(name)
}

fn sleeper() -> Vec<String> {
    vec!["sleep".to_string(), "60".to_string()]
}

#[test]
fn r_an_existence_check_misses_an_absent_session_beside_one_whose_name_extends_it() {
    let server = Server::start(&[(CREW2, "c10")]);
    let backend = server.backend();
    assert!(
        !backend.has_session(&session(CREW)).expect("has_session"),
        "has_session({CREW}) must answer false while only {CREW2} exists"
    );
    assert!(backend.has_session(&session(CREW2)).expect("has_session"), "the live exact session is found");
}

#[test]
fn r_a_window_listing_of_an_absent_session_never_lists_the_siblings_windows() {
    let server = Server::start(&[(CREW2, "c10")]);
    let listed = server.backend().list_windows(&session(CREW));
    assert!(
        listed.as_ref().map_or(true, Vec::is_empty),
        "list_windows({CREW}) must not list {CREW2}'s windows: {listed:?}"
    );
}

#[test]
fn r_a_session_kill_aimed_at_an_absent_session_never_kills_the_sibling() {
    let server = Server::start(&[(CREW2, "c10")]);
    let result = server.backend().kill_session(&session(CREW));
    assert_eq!(
        server.sessions(),
        vec![CREW2.to_string()],
        "kill_session({CREW}) must leave {CREW2} alive (result {result:?})"
    );
}

#[test]
fn r_a_new_window_aimed_at_an_absent_session_never_opens_in_the_sibling() {
    let server = Server::start(&[(CREW2, "c10")]);
    server.watch_new_windows();
    let cwd = std::env::temp_dir();
    let result = server.backend().spawn_into(&session(CREW), &window("intr"), &sleeper(), &cwd, &BTreeMap::new());
    assert!(
        !server.new_window_happened(),
        "spawn_into({CREW}) must never open a window in {CREW2} (result {result:?})"
    );
    assert!(result.is_err(), "spawn_into an absent session is refused: {result:?}");
    assert_eq!(server.windows(CREW2), vec!["c10".to_string()]);
}

#[test]
fn r_the_owner_marker_of_an_absent_session_is_never_the_siblings() {
    let server = Server::start(&[(CREW2, "c10")]);
    let backend = server.backend();
    let workspace = std::env::temp_dir();
    backend
        .set_session_owner_with_generation(&session(CREW2), &workspace, "crew2", "g2")
        .expect("writing the owner marker of a live exact session succeeds");
    let sibling = backend.session_owner(&session(CREW2)).expect("read").expect("crew2 marker");
    assert_eq!((sibling.team.as_str(), sibling.generation.as_str()), ("crew2", "g2"));

    let read = backend.session_owner(&session(CREW)).expect("read");
    assert!(read.is_none(), "the marker read for absent {CREW} must not return {CREW2}'s: {read:?}");

    let write = backend.set_session_owner_with_generation(&session(CREW), &workspace, "crew", "g1");
    let after = backend.session_owner(&session(CREW2)).expect("read").expect("crew2 marker");
    assert_eq!(
        (after.team.as_str(), after.generation.as_str()),
        ("crew2", "g2"),
        "a marker write aimed at absent {CREW} must not overwrite {CREW2}'s (result {write:?})"
    );
}

#[test]
fn r_a_window_kill_for_a_gone_seat_never_kills_a_window_whose_name_extends_it() {
    let server = Server::start(&[(CREW2, "c10")]);
    let target = Target::SessionWindow { session: session(CREW2), window: window("c1") };
    let result = server.backend().kill_window(&target);
    assert_eq!(
        server.windows(CREW2),
        vec!["c10".to_string()],
        "kill_window({CREW2}:c1) must leave c10 alive (result {result:?})"
    );
}

#[test]
fn r_window_options_for_a_gone_seat_never_land_on_a_window_whose_name_extends_it() {
    let server = Server::start(&[(CREW2, "c10")]);
    let backend = server.backend();
    let set = backend.set_window_option(&session(CREW2), &window("c1"), "@u10_probe", "set");
    assert_eq!(
        server.window_option(CREW2, "c10", "@u10_probe"),
        "",
        "set_window_option({CREW2}:c1) must not set c10's option (result {set:?})"
    );
    let title = backend.configure_adaptive_pane_title(&session(CREW2), &window("c1"), &PaneId::new("%999"), "t");
    assert_ne!(
        server.window_option(CREW2, "c10", "pane-border-status"),
        "bottom",
        "configure_adaptive_pane_title({CREW2}:c1) must not configure c10 (result {title:?})"
    );
}

#[test]
fn r_a_split_for_a_gone_seat_never_splits_a_window_whose_name_extends_it() {
    let server = Server::start(&[(CREW2, "c10")]);
    let cwd = std::env::temp_dir();
    let result = server.backend().spawn_split_with_env_unset(
        &session(CREW2), &window("c1"), &sleeper(), &cwd, &BTreeMap::new(), &[],
    );
    assert_eq!(
        server.panes_in(CREW2, "c10"),
        1,
        "a split aimed at {CREW2}:c1 must not split c10 (result {result:?})"
    );
}

/// Guard: exact targets still reach live sessions and windows, including the
/// window- and pane-grammar commands, for which a bare `=<session>` fails.
#[test]
fn g_exact_targets_still_reach_live_sessions_and_windows() {
    let server = Server::start(&[(CREW, "c1"), (CREW2, "c10")]);
    let backend = server.backend();
    let workspace = std::env::temp_dir();

    assert!(backend.has_session(&session(CREW)).expect("has_session"));
    assert_eq!(backend.list_windows(&session(CREW)).expect("list_windows"), vec![window("c1")]);

    backend
        .set_session_owner_with_generation(&session(CREW), &workspace, "crew", "g1")
        .expect("owner marker write on a live session");
    let owner = backend.session_owner(&session(CREW)).expect("read").expect("crew marker");
    assert_eq!((owner.team.as_str(), owner.generation.as_str()), ("crew", "g1"));
    assert!(backend.session_owner(&session(CREW2)).expect("read").is_none(), "crew2 has no marker");

    let cwd = std::env::temp_dir();
    let spawned = backend
        .spawn_into(&session(CREW), &window("w2"), &sleeper(), &cwd, &BTreeMap::new())
        .expect("spawn_into a live session");
    assert_eq!(spawned.session, session(CREW));
    assert_eq!(server.windows(CREW), vec!["c1".to_string(), "w2".to_string()]);
    assert_eq!(server.windows(CREW2), vec!["c10".to_string()]);

    backend
        .set_window_option(&session(CREW), &window("c1"), "@u10_probe", "set")
        .expect("window option on a live window");
    assert_eq!(server.window_option(CREW, "c1", "@u10_probe"), "set");
    assert_eq!(server.window_option(CREW2, "c10", "@u10_probe"), "");

    backend
        .kill_window(&Target::SessionWindow { session: session(CREW), window: window("w2") })
        .expect("kill a live window");
    assert_eq!(server.windows(CREW), vec!["c1".to_string()]);

    backend.kill_session(&session(CREW)).expect("kill a live session");
    assert_eq!(server.sessions(), vec![CREW2.to_string()]);
}
