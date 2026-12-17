//! P0-H3-9 RED (LE22): a refused nested start leaves state unchanged.
//!
//! Contract (L2 `a-team-started-from-a-teammates-pane-becomes-a-nested-team-
//! of-its-parent`): the depth and parent are written with the new team's state
//! and only by a start that is not refused. A nested start refused with
//! `tmux session already exists: <session>` (or any other refusal) leaves
//! `state.json` byte-identical: no `teams.<child>`, no `parent_team_key` or
//! `team_depth`, no new seat rows, and the top-level projection still names the
//! team it named before.
//!
//! Hermetic: the shipped binary runs with a cleared environment, a private HOME
//! and a PATH holding only a tmux shim that answers the caller-pane probe and
//! reports the child team's session as already existing. Nothing is spawned.

#![cfg(unix)]
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

use serde_json::{json, Value};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

const PARENT: &str = "team-parent";

// The caller pane %7 is a live Claude pane whose path is the workspace; every
// session query for the child team says the session already exists.
const TMUX: &str = r#"#!/bin/sh
case "$1" in -L|-S) shift 2;; esac
case "$*" in
 'display-message -p -t %7 -F #{pane_current_command}') echo claude; exit 0;;
 'list-panes -a -F #{pane_id}__TA_FIELD__'*) printf '%%7__TA_FIELD__caller__TA_FIELD__0__TA_FIELD__leader__TA_FIELD__0__TA_FIELD__tty__TA_FIELD__claude__TA_FIELD__1__TA_FIELD__%s__TA_FIELD__1__TA_FIELD__0__TA_FIELD__<PID>__TA_FIELD__\n' "$PWD"; exit 0;;
 *has-session*-child*) exit 0;;
 *) printf '%s\n' "$*" >> "$OTHER_TMUX"; exit 64;;
esac
"#;

struct Case {
    root: PathBuf,
    ws: PathBuf,
    state: PathBuf,
    bin: PathBuf,
    home: PathBuf,
    tmp: PathBuf,
    other_tmux: PathBuf,
}

impl Drop for Case {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

impl Case {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let base = std::env::var_os("TEAM_AGENT_TEST_TMP")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        fs::create_dir_all(&base).unwrap();
        let root = base.canonicalize().unwrap().join(format!(
            "le22-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        let ws = root.join("w");
        let tmp = root.join("t");
        let bin = root.join("b");
        let home = root.join("h");
        let state = ws.join(".team/runtime/state.json");
        for path in [state.parent().unwrap(), &tmp, &bin, &home] {
            fs::create_dir_all(path).unwrap();
        }
        let shim = bin.join("tmux");
        fs::write(
            &shim,
            TMUX.replace("<PID>", &std::process::id().to_string()),
        )
        .unwrap();
        fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).unwrap();
        let other_tmux = root.join("other-tmux");
        fs::write(&other_tmux, "").unwrap();
        let roles = ws.join("roles");
        fs::create_dir_all(roles.join("agents")).unwrap();
        fs::write(
            roles.join("TEAM.md"),
            "---\nname: child\n---\nChild team.\n",
        )
        .unwrap();
        fs::write(
            roles.join("agents/w.md"),
            "---\nprovider: fake\n---\nA worker.\n",
        )
        .unwrap();
        Self {
            root,
            ws,
            state,
            bin,
            home,
            tmp,
            other_tmux,
        }
    }

    fn nested_start(&self) -> Output {
        Command::new(env!("CARGO_BIN_EXE_team-agent"))
            .current_dir(&self.ws)
            .env_clear()
            .env("PATH", &self.bin)
            .env("HOME", &self.home)
            .env("TMPDIR", &self.tmp)
            .env("TMUX_TMPDIR", &self.tmp)
            .env("TEAM_AGENT_TEST_TMP", &self.tmp)
            .env("OTHER_TMUX", &self.other_tmux)
            .env("TMUX_PANE", "%7")
            .env("TMUX", format!("{},1,0", self.tmp.join("s").display()))
            .args(["start", "--team", "child", "--from"])
            .arg(self.ws.join("roles"))
            .arg("--workspace")
            .arg(&self.ws)
            .arg("--json")
            .output()
            .expect("run nested start")
    }
}

fn parent_state() -> Value {
    json!({
        "active_team_key": PARENT,
        "team_key": PARENT,
        "team_depth": 1,
        "agents": {"lead": {"agent_id": "lead", "provider": "claude", "status": "running"}},
        "teams": {
            PARENT: {
                "team_key": PARENT,
                "team_depth": 1,
                "agents": {"lead": {"agent_id": "lead", "provider": "claude", "status": "running"}}
            }
        }
    })
}

#[test]
fn le22_nested_start_refused_for_an_existing_child_session_leaves_state_byte_identical() {
    let case = Case::new();
    let mut parent = parent_state();
    let lead = &mut parent["teams"][PARENT]["agents"]["lead"];
    lead["pane_id"] = json!("%7");
    lead["pane_pid"] = json!(std::process::id());
    lead["pane_birth_identity"] = json!(
        team_agent_contract::host::process::process_birth_identity(std::process::id()).unwrap()
    );
    lead["native_endpoint"] = json!(case.tmp.join("s"));
    let before = serde_json::to_vec_pretty(&parent).unwrap();
    fs::write(&case.state, &before).unwrap();

    let out = case.nested_start();
    let message = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    // Precondition: the start really was refused for the existing child session.
    assert!(
        !out.status.success() && message.contains("tmux session already exists"),
        "setup: the nested start must be refused for the existing child session; \
         output={message}; other tmux calls={}",
        fs::read_to_string(&case.other_tmux).unwrap_or_default()
    );

    let after = fs::read(&case.state).expect("state.json still present");
    let after_value: Value = serde_json::from_slice(&after).unwrap();
    assert!(
        after_value["teams"].get("child").is_none(),
        "LE22: a refused nested start writes no teams.child (no parent_team_key, team_depth or \
         seat rows); teams.child={}",
        after_value["teams"]["child"]
    );
    for key in [
        "active_team_key",
        "team_key",
        "session_name",
        "team_dir",
        "agents",
        "team_depth",
        "parent_team_key",
    ] {
        assert_eq!(
            after_value.get(key),
            parent_state().get(key),
            "LE22: a refused nested start leaves the top-level `{key}` naming the team it named before"
        );
    }
    assert_eq!(
        after, before,
        "LE22: a refused nested start leaves state.json byte-identical"
    );
}
