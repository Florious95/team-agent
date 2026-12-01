#![cfg(unix)]

use serde_json::{json, Value};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, UNIX_EPOCH};

const PARENT: &str = "team-bug084";
const RICH: &str = include_str!("fixtures/wp_t3/state-rich.canonical.json");

// Nothing is forwarded to the host. CreateTeam annotates the child before asking
// whether the new worker session exists; claim that session to stop before spawn.
const TMUX: &str = r#"#!/bin/sh
case "$1" in -L|-S) shift 2;; esac
case "$*" in
 'display-message -p -t %7 -F #{pane_current_command}') echo claude;;
 'list-panes -a -F #{pane_id}__TA_FIELD__'*) printf '%%7__TA_FIELD__caller__TA_FIELD__0__TA_FIELD__leader__TA_FIELD__0__TA_FIELD__tty__TA_FIELD__claude__TA_FIELD__1__TA_FIELD__%s__TA_FIELD__1__TA_FIELD__0__TA_FIELD__1__TA_FIELD__\n' "$PWD";;
 'has-session -t team-'*'-child') exit 0;;
 *) printf '%s\n' "$*" >> "$BAD_TMUX"; exit 64;;
esac
"#;

struct Case {
    root: PathBuf,
    ws: PathBuf,
    state: PathBuf,
    bin: PathBuf,
    home: PathBuf,
    tmp: PathBuf,
    bad_tmux: PathBuf,
}

impl Drop for Case {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

impl Case {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().canonicalize().unwrap().join(format!(
            "t3-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&dir).unwrap();
        let ws = dir.join("w");
        let tmp = dir.join("t");
        let bin = dir.join("b");
        let home = dir.join("h");
        let state = ws.join(".team/runtime/state.json");
        for path in [state.parent().unwrap(), &tmp, &bin, &home] {
            fs::create_dir_all(path).unwrap();
        }
        let shim = bin.join("tmux");
        fs::write(&shim, TMUX).unwrap();
        fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).unwrap();
        let bad_tmux = dir.join("unexpected-tmux");
        fs::write(&bad_tmux, "").unwrap();
        Self {
            root: dir,
            ws,
            state,
            bin,
            home,
            tmp,
            bad_tmux,
        }
    }

    fn cli(&self, verb: &str) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_team-agent"));
        cmd.current_dir(&self.ws)
            .env_clear()
            .env("PATH", &self.bin)
            .env("HOME", &self.home)
            .env("TMPDIR", &self.tmp)
            .env("TMUX_TMPDIR", &self.tmp)
            .env("TEAM_AGENT_TEST_TMP", &self.tmp)
            .env("BAD_TMUX", &self.bad_tmux)
            .arg(verb)
            .arg("--workspace")
            .arg(&self.ws)
            .arg("--json");
        cmd
    }

    fn checked_output(&self, cmd: &mut Command) -> Output {
        let out = cmd.output().unwrap();
        assert_eq!(
            fs::read_to_string(&self.bad_tmux).unwrap(),
            "",
            "unexpected tmux request: {out:?}"
        );
        out
    }

    fn start(&self, before: &Value, expected: u64) -> Value {
        assert!(before["teams"].get("child").is_none());
        fs::write(&self.state, serde_json::to_vec(before).unwrap()).unwrap();
        let roles = self.ws.join("roles");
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
        let out = self.checked_output(
            self.cli("start")
                .args(["--team", "child", "--from"])
                .arg(roles)
                .env("TEAM_AGENT_OWNER_TEAM_ID", PARENT)
                .env("TEAM_AGENT_WORKSPACE", &self.ws)
                .env("TMUX_PANE", "%7")
                .env("TMUX", format!("{},1,0", self.tmp.join("s").display())),
        );
        let after: Value = serde_json::from_slice(&fs::read(&self.state).unwrap()).unwrap();
        let child = &after["teams"]["child"];
        let msg = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            !out.status.success() && msg.contains("tmux session already exists: "),
            "start did not reach session conflict: {msg}"
        );
        let session = child["session_name"]
            .as_str()
            .expect("missing new child/session");
        assert!(
            msg.contains(&format!("tmux session already exists: {session}")),
            "{msg}"
        );
        assert_eq!(child["parent_team_key"], PARENT);
        assert_eq!(
            child["team_depth"].as_u64(),
            Some(expected),
            "input depth {:?}",
            before["teams"][PARENT].get("team_depth")
        );
        after
    }

    fn registry_entry(&self) {
        let entry = team_agent::leader::registry::build_entry(
            &self.ws,
            PARENT,
            "tmux",
            json!({}),
            1,
            "claim-leader",
            "2026-01-01T00:00:00Z".into(),
        );
        let dir = self.home.join(".team-agent/leaders");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("parent.json"), serde_json::to_vec(&entry).unwrap()).unwrap();
    }
}

fn with_depth(depth: Option<Value>) -> Value {
    let mut state = json!({"active_team_key":"other", "team_depth":77, "teams":{PARENT:{"team_key":PARENT}, "other":{"team_depth":45}}});
    if let Some(d) = depth {
        state["teams"][PARENT]["team_depth"] = d;
    }
    state
}

#[test]
fn child_adds_one_to_selected_parent_depth() {
    for (parent, child) in [(1, 2), (2, 3), (5, 6)] {
        Case::new().start(&with_depth(Some(json!(parent))), child);
    }
}

#[test]
fn only_unsigned_integer_parent_depth_overrides_default() {
    for depth in [
        None,
        Some(Value::Null),
        Some(json!("5")),
        Some(json!(-5)),
        Some(json!(2.0)),
    ] {
        Case::new().start(&with_depth(depth), 2);
    }
}

#[test]
fn readonly_commands_neither_rewrite_nor_create_state() {
    for present in [true, false] {
        let c = Case::new();
        c.registry_entry();
        let bytes = br#"{ "session_name": "team-bug084", "agents": {"t3worker": {"agent_id":"t3worker", "provider":"pi", "status":"running"}} }"#;
        let mtime = present.then(|| {
            fs::write(&c.state, bytes).unwrap();
            fs::File::options()
                .write(true)
                .open(&c.state)
                .unwrap()
                .set_modified(UNIX_EPOCH + Duration::from_secs(946684800))
                .unwrap();
            fs::metadata(&c.state).unwrap().modified().unwrap()
        });
        for verb in ["status", "leaders"] {
            let mut cmd = c.cli(verb);
            if verb == "leaders" {
                cmd.arg("--all");
            }
            let out = c.checked_output(&mut cmd);
            if let Some(mtime) = mtime {
                assert_eq!(
                    fs::read(&c.state).unwrap().as_slice(),
                    bytes,
                    "{verb} changed bytes"
                );
                assert_eq!(
                    fs::metadata(&c.state).unwrap().modified().unwrap(),
                    mtime,
                    "{verb} changed mtime"
                );
            } else {
                assert!(!c.state.try_exists().unwrap(), "{verb} created state.json");
            }
            assert!(out.status.success(), "{verb}: {out:?}");
            let value: Value = serde_json::from_slice(&out.stdout).unwrap();
            if verb == "leaders" {
                assert_eq!(value["leaders"][0]["team_key"], PARENT, "{value}");
            } else {
                let nodes = value["nodes"].as_array().expect("status nodes");
                if present {
                    assert!(nodes.iter().any(|n| n["name"] == "t3worker"), "{value}");
                } else {
                    assert!(nodes.is_empty(), "{value}");
                }
            }
        }
    }
}

fn assert_order(before: &Value, after: &Value, new_keys: &[&str]) {
    let old = before.as_object().unwrap();
    let (kept, added): (Vec<_>, Vec<_>) = after
        .as_object()
        .unwrap()
        .keys()
        .partition(|k| old.contains_key(*k));
    assert_eq!(
        kept,
        old.keys().collect::<Vec<_>>(),
        "pre-existing key order"
    );
    assert!(
        added.iter().all(|k| new_keys.contains(&k.as_str())),
        "unexpected added keys: {added:?}"
    );
}

fn rich(c: &Case) -> Value {
    // Replace the fixture's path prefix with JSON-escaped fixture-local input.
    let quoted = serde_json::to_string(&c.ws).unwrap();
    let mut before: Value =
        serde_json::from_str(&RICH.replace("/tmp/team-bug084", &quoted[1..quoted.len() - 1]))
            .unwrap();
    before["x-root"] = json!({"z":null,"a":[{"y":"雪", "b":3},false]});
    before["teams"][PARENT]["x-parent"] = json!({"omega":[1,null],"alpha":{"z":true,"a":0}});
    before
}

fn assert_extension(old: &Value, new: &Value, key: &str, allowed: &[&str]) {
    assert_eq!(
        serde_json::to_string(&new[key]).unwrap(),
        serde_json::to_string(&old[key]).unwrap()
    );
    assert_order(old, new, allowed);
}

#[test]
fn child_start_preserves_ordered_parent_extension() {
    let c = Case::new();
    let before = rich(&c);
    let after = c.start(&before, 2);
    assert_extension(
        &before["teams"][PARENT],
        &after["teams"][PARENT],
        "x-parent",
        &["team_key"],
    );
}

#[test]
fn sibling_write_preserves_ordered_rich_document() {
    use team_agent::state::repository::{StateRepository, StateWriteIntent};
    let c = Case::new();
    // Updating a primary team may intentionally switch the root projection.
    // Target an existing secondary team to make this write unrelated at root.
    let mut before = rich(&c);
    before["teams"]["sibling"] = json!({"session_name":"sibling","team_dir":c.ws,"active_team_key":"sibling","coordinator":{},"team_depth":1});
    fs::write(&c.state, serde_json::to_vec(&before).unwrap()).unwrap();
    StateRepository::new(&c.ws)
        .commit(
            StateWriteIntent::AnnotateTeamDepth {
                team_key: "sibling",
            },
            |team| team["team_depth"] = json!(4),
        )
        .unwrap();
    let after: Value = serde_json::from_slice(&fs::read(&c.state).unwrap()).unwrap();
    assert_eq!(after["teams"]["sibling"]["team_depth"].as_u64(), Some(4));
    assert_extension(&before, &after, "x-root", &[]);
    assert_extension(
        &before["teams"][PARENT],
        &after["teams"][PARENT],
        "x-parent",
        &[],
    );
    before["teams"]["sibling"]["team_depth"] = json!(4);
    // Canonical fixture predates receiver UUID migration. The generated identity
    // may depend on workspace/user; only this new nonempty string is normalized.
    let uuid = after["leader_receiver"]["leader_session_uuid"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap();
    before["leader_receiver"]["leader_session_uuid"] = json!(uuid);
    assert_eq!(
        serde_json::to_string(&after).unwrap(),
        serde_json::to_string(&before).unwrap()
    );
}
