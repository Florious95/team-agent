//! P0-H3-5 RED (LE10, maintainer decision D2): `attach-app-server-leader`
//! replaces a live owner only with `--confirm`.
//!
//! Contract (L2 `attach-app-server-leader-binds-a-verified-codex-app-server-
//! thread-as-the-leader-channel`): before any write the command applies the
//! same owner liveness rule as `claim-leader` to the team's recorded owner. A
//! vacant owner, or one that rule finds dead, is replaced without `--confirm`.
//! A live owner is replaced only with `--confirm`; without it the command is
//! refused with the claim refusal payload (`status: refused`,
//! `reason: force_confirm_required`), exit code 1, no registry entry, and the
//! team state stays byte-identical.
//!
//! Hermetic: the shipped binary runs with a cleared environment, a private HOME
//! and cwd, a fake Codex app-server on a private unix socket, and a PATH tmux
//! shim that renders any requested pane format from a one-pane table (the
//! recorded owner pane, or no pane at all when the owner is dead). No real tmux
//! server, provider or user registry is touched.

#![cfg(unix)]
#![allow(dead_code, clippy::expect_used, clippy::panic, clippy::unwrap_used)]

#[path = "../src/app_server_test_support.rs"]
mod app_server_test_support;

use serde_json::{json, Value};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

const TEAM: &str = "team-a";
const OWNER_PANE: &str = "%41";
const OWNER_SESSION: &str = "team-agent-leader-claude_code-owner";
const OWNER_PID: &str = "4141";
const OWNER_UUID: &str = "0123456789abcdef0123456789abcdef";
const THREAD: &str = "thread-le10";

// Renders every `#{field}` of a requested format for the owner pane; prints no
// pane at all when $LE10_OWNER_STATE says the owner is dead.
const TMUX: &str = r#"#!/bin/sh
printf '%s\n' "$*" >> "$LE10_TMUX_LOG"
fmt=
previous=
for arg in "$@"; do
  if [ "$previous" = "-F" ]; then fmt="$arg"; fi
  previous="$arg"
done
case " $* " in
  *" -V "*) printf 'tmux 3.4\n'; exit 0;;
esac
render() {
  printf '%s\n' "$1" | sed \
    -e "s|#{pane_id}|$LE10_OWNER_PANE|g" \
    -e "s|#{session_name}|$LE10_OWNER_SESSION|g" \
    -e "s|#{window_index}|0|g" -e "s|#{window_name}|claude_code|g" -e "s|#{pane_index}|0|g" \
    -e "s|#{pane_tty}|/dev/ttys041|g" -e "s|#{pane_current_command}|claude|g" \
    -e "s|#{pane_active}|1|g" -e "s|#{pane_current_path}|$LE10_WORKSPACE|g" \
    -e "s|#{session_attached}|1|g" -e "s|#{pane_in_mode}|0|g" \
    -e "s|#{pane_pid}|$LE10_OWNER_PID|g" -e "s|#{pane_dead}|0|g" \
    -e 's|#{[^}]*}||g'
}
case " $* " in
  *" list-panes "*)
    [ "$(cat "$LE10_OWNER_STATE")" = live ] && [ -n "$fmt" ] && render "$fmt"
    exit 0;;
  *" display-message "*)
    [ "$(cat "$LE10_OWNER_STATE")" = live ] || { printf "can't find pane: %s\n" "$LE10_OWNER_PANE" >&2; exit 1; }
    if [ -z "$fmt" ]; then for a in "$@"; do fmt="$a"; done; fi
    render "$fmt"; exit 0;;
  *" has-session "*)
    [ "$(cat "$LE10_OWNER_STATE")" = live ]; exit $?;;
esac
exit 0
"#;

struct Case {
    root: PathBuf,
    ws: PathBuf,
    home: PathBuf,
    bin: PathBuf,
    owner_socket: PathBuf,
    owner_state: PathBuf,
    tmux_log: PathBuf,
    _socket: UnixListener,
    server: app_server_test_support::FakeAppServer,
}

impl Drop for Case {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

impl Case {
    fn new(tag: &str, owner: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let root = PathBuf::from(format!("/tmp/le10-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let ws = root.join("w");
        let home = root.join("h");
        let bin = root.join("b");
        for path in [&ws, &home.join(".team-agent/leaders"), &bin] {
            fs::create_dir_all(path).unwrap();
        }
        let ws = ws.canonicalize().unwrap();
        let shim = bin.join("tmux");
        fs::write(&shim, TMUX).unwrap();
        fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).unwrap();
        let owner_socket = root.join("o.sock");
        let socket = UnixListener::bind(&owner_socket).unwrap();
        let owner_state = root.join("owner-state");
        fs::write(&owner_state, owner).unwrap();
        let tmux_log = root.join("tmux.log");
        fs::write(&tmux_log, "").unwrap();
        let server = app_server_test_support::FakeAppServer::start(
            &format!("le10{tag}{n}"),
            app_server_test_support::FakeAppServerScript::happy(THREAD, "session-le10", ws.to_str().unwrap()),
        );
        Self { root, ws, home, bin, owner_socket, owner_state, tmux_log, _socket: socket, server }
    }

    fn state_path(&self) -> PathBuf {
        self.ws.join(".team/runtime/state.json")
    }

    fn seed(&self, with_owner: bool) -> Vec<u8> {
        let socket = self.owner_socket.to_str().unwrap();
        let mut team = json!({"team_key": TEAM, "agents": {}});
        if with_owner {
            team["owner_epoch"] = json!(1);
            team["team_owner"] = json!({
                "pane_id": OWNER_PANE, "tmux_socket": socket, "provider": "claude_code",
                "leader_session_uuid": OWNER_UUID, "owner_epoch": 1, "claimed_via": "claim-leader",
                "session_name": OWNER_SESSION, "pane_pid": OWNER_PID.parse::<u64>().unwrap()
            });
            team["leader_receiver"] = json!({
                "status": "attached", "mode": "direct_tmux", "transport_kind": "direct_tmux",
                "pane_id": OWNER_PANE, "tmux_socket": socket, "provider": "claude_code",
                "leader_session_uuid": OWNER_UUID, "owner_epoch": 1,
                "session_name": OWNER_SESSION, "pane_pid": OWNER_PID.parse::<u64>().unwrap()
            });
        }
        let state = json!({"active_team_key": TEAM, "teams": {TEAM: team}});
        fs::create_dir_all(self.state_path().parent().unwrap()).unwrap();
        let bytes = serde_json::to_vec_pretty(&state).unwrap();
        fs::write(self.state_path(), &bytes).unwrap();
        bytes
    }

    fn attach(&self, confirm: bool) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_team-agent"));
        command
            .current_dir(&self.ws)
            .env_clear()
            .env("HOME", &self.home)
            .env("PATH", format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", self.bin.display()))
            .env("TMPDIR", &self.root)
            .env("TMUX_TMPDIR", &self.root)
            .env("TEAM_AGENT_TEST_TMP", &self.root)
            .env("LE10_TMUX_LOG", &self.tmux_log)
            .env("LE10_OWNER_STATE", &self.owner_state)
            .env("LE10_OWNER_PANE", OWNER_PANE)
            .env("LE10_OWNER_SESSION", OWNER_SESSION)
            .env("LE10_OWNER_PID", OWNER_PID)
            .env("LE10_WORKSPACE", &self.ws)
            .args(["attach-app-server-leader", "--workspace"])
            .arg(&self.ws)
            .args(["--team", TEAM, "--socket", self.server.endpoint(), "--thread-id", THREAD, "--json"]);
        if confirm {
            command.arg("--confirm");
        }
        command.output().expect("run attach-app-server-leader")
    }

    fn registry_files(&self) -> Vec<String> {
        fs::read_dir(self.home.join(".team-agent/leaders"))
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect()
    }
}

fn payload(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout)
        .or_else(|_| serde_json::from_slice(&out.stderr))
        .unwrap_or_else(|_| json!({"unparsed_stdout": String::from_utf8_lossy(&out.stdout), "unparsed_stderr": String::from_utf8_lossy(&out.stderr)}))
}

fn bound_to_app_server(case: &Case) -> Value {
    let state: Value = serde_json::from_slice(&fs::read(case.state_path()).unwrap()).unwrap();
    state["teams"][TEAM].clone()
}

#[test]
fn le10_live_owner_without_confirm_is_refused_and_writes_nothing() {
    let case = Case::new("live", "live");
    let before = case.seed(true);
    let out = case.attach(false);
    let value = payload(&out);
    let after = fs::read(case.state_path()).unwrap();
    assert_eq!(
        value["status"], "refused",
        "D2/LE10: attach-app-server-leader over a live owner without --confirm must be refused \
         (the claim refusal payload), not bind; exit={:?} payload={value} tmux_log={}",
        out.status.code(),
        fs::read_to_string(&case.tmux_log).unwrap()
    );
    assert_eq!(value["ok"], false, "D2/LE10: refusal payload ok=false; payload={value}");
    assert_eq!(
        value["reason"], "force_confirm_required",
        "D2/LE10: refusal reason is force_confirm_required; payload={value}"
    );
    assert_eq!(out.status.code(), Some(1), "D2/LE10: refusal exits 1; payload={value}");
    assert_eq!(
        after, before,
        "D2/LE10: a refused attach leaves the team state byte-identical (owner, receiver, epoch)"
    );
    assert!(
        case.registry_files().is_empty(),
        "D2/LE10: a refused attach writes no registry entry; files={:?}",
        case.registry_files()
    );
}

#[test]
fn le10_live_owner_with_confirm_is_replaced() {
    let case = Case::new("confirm", "live");
    case.seed(true);
    let out = case.attach(true);
    let value = payload(&out);
    assert_eq!(value["ok"], true, "D2/LE10: --confirm replaces a live owner; payload={value}");
    assert_eq!(value["status"], "claimed", "payload={value}");
    let team = bound_to_app_server(&case);
    assert_eq!(team["leader_receiver"]["transport_kind"], "codex_app_server", "team={team}");
    assert_eq!(team["owner_epoch"], 2, "epoch advances by one; team={team}");
}

#[test]
fn le10_dead_or_vacant_owner_is_replaced_without_confirm() {
    for (tag, owner_state, with_owner) in [("dead", "dead", true), ("vacant", "dead", false)] {
        let case = Case::new(tag, owner_state);
        case.seed(with_owner);
        let out = case.attach(false);
        let value = payload(&out);
        assert_eq!(
            value["ok"], true,
            "D2/LE10 {tag}: a vacant or dead owner is replaced without --confirm; payload={value}"
        );
        assert_eq!(value["status"], "claimed", "{tag}: payload={value}");
        let team = bound_to_app_server(&case);
        assert_eq!(team["leader_receiver"]["transport_kind"], "codex_app_server", "{tag}: team={team}");
    }
}
