#![cfg(unix)]
#![allow(clippy::unwrap_used)]
//! CLI identity fences: a changed plan and a rejected physical stop are not interchangeable.

use serde_json::{json, Value};
use std::{
    env, fs,
    os::unix::{fs::PermissionsExt, net::UnixListener},
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::atomic::{AtomicU32, Ordering},
};
use team_agent::contract_runtime::backend;
use team_agent_contract::host::process::{process_birth_identity, resolve_cwd};

const CLI: &str = env!("CARGO_BIN_EXE_team-agent");
const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/wp_t1");

fn write(path: &Path, data: impl AsRef<[u8]>) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, data).unwrap();
}

struct Fixture {
    root: PathBuf,
    workspace: PathBuf,
    scope: String,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}
impl Fixture {
    fn new() -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let root = env::temp_dir().canonicalize().unwrap().join(format!(
            "w1{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        assert!(
            root.join("s").as_os_str().len() < 103,
            "socket path too long: {root:?}"
        );
        let workspace = root.join("w");
        for p in ["w", "home", "bin", "tmp", "tm"] {
            fs::create_dir(root.join(p)).unwrap();
        }
        let scope = backend::scope_for(&resolve_cwd(&workspace).unwrap(), "fixture")
            .unwrap()
            .as_str()
            .to_owned();
        let fixture = Self {
            root,
            workspace,
            scope,
        };
        fixture.shim("tmux");
        for name in ["copilot", "codex", "agent", "pi", "claude", "unknown-seat"] {
            std::os::unix::fs::symlink(
                Path::new(FIXTURES).join("no-provider"),
                fixture.root.join("bin").join(name),
            )
            .unwrap();
        }
        fixture
    }
    fn shim(&self, text: &str) {
        let path = self.root.join("bin/tmux");
        if path.is_symlink() {
            fs::remove_file(&path).unwrap();
        }
        std::os::unix::fs::symlink(Path::new(FIXTURES).join(text), path).unwrap();
    }
    fn binding(&self) {
        let scope = &self.scope;
        let dir = self.workspace.join(".team/runtime/contract").join(scope);
        let value = json!({"version":1,"workspace":resolve_cwd(&self.workspace).unwrap(),"team":"fixture","scope":scope,
            "endpoint":format!("framework:{scope}"),"candidate":CLI,"candidate_sha256":vec![0;32],"tmux":self.root.join("bin/tmux"),"transport_root":self.root.join("lost")});
        write(&dir.join("framework-binding.json"), value.to_string());
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
    }
    fn spec(&self) {
        write(
            &self.workspace.join("TEAM.md"),
            "---\nname: fixture\nprovider: copilot\n---\nFixture\n",
        );
        write(
            &self.workspace.join("agents/worker.md"),
            "---\nname: worker\nprovider: copilot\nmodel: gpt-5\n---\nWorker\n",
        );
        let spec = team_agent::compiler::compile_team(&self.workspace).unwrap();
        write(
            &self.workspace.join(".team/runtime/fixture/team.spec.yaml"),
            team_agent::model::yaml::dumps(&spec),
        );
    }
    fn native(&self) -> Value {
        json!({"provider":"codex_tui","status":"running","runtime_family":"contract","contract_scope":self.scope,
            "contract_instance":"instance-a","generation":3,"native_endpoint":self.root.join("s"),"native_pane":"%7"})
    }
    fn state(&self, row: &Value) -> Vec<u8> {
        let entry = json!({"team_key":"fixture","team_dir":self.workspace,"status":"alive","session_name":"sess","generation":"owner-1",
            "tmux_socket":self.root.join("s"),"agents":{"worker":row},"tasks":{}});
        let mut raw = entry.clone();
        raw["active_team_key"] = json!("fixture");
        raw["teams"] = json!({"fixture":entry});
        serde_json::to_vec(&raw).unwrap()
    }
    fn state_path(&self) -> PathBuf {
        self.workspace.join(".team/runtime/state.json")
    }
    fn run(&self, row: &Value, verb: &str, dry: bool) -> Output {
        if !dry {
            assert_eq!(verb, "stop");
            safe_pids(row);
            assert_ne!(
                row.get("pane_pid").and_then(Value::as_u64),
                Some(u64::from(std::process::id()))
            );
        }
        write(&self.state_path(), self.state(row));
        let mut c = Command::new(CLI);
        c.env_clear()
            .current_dir(&self.workspace)
            .env("HOME", self.root.join("home"))
            .env("TMPDIR", self.root.join("tmp"))
            .env("TEAM_AGENT_TEST_TMP", self.root.join("tmp"))
            .env("TMUX_TMPDIR", self.root.join("tm"))
            .env("ROOT", &self.root)
            .env(
                "PATH",
                env::join_paths([
                    self.root.join("bin"),
                    PathBuf::from("/usr/bin"),
                    PathBuf::from("/bin"),
                ])
                .unwrap(),
            );
        if dry {
            c.env("LIVE_PID", std::process::id().to_string());
        }
        c.args([verb, "worker", "--workspace"])
            .arg(&self.workspace)
            .args(["--team", "fixture", "--json"]);
        if dry {
            c.arg("--dry-run");
        }
        let out = c.output().unwrap();
        assert!(
            out.stderr.is_empty(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let log = fs::read_to_string(self.root.join("log")).unwrap_or_default();
        assert!(
            log.is_empty(),
            "{log}\n{}",
            String::from_utf8_lossy(&out.stdout)
        );
        out
    }
    fn compare(&self, o: &Output, name: &str, exit: i32) {
        let stdout = std::str::from_utf8(&o.stdout).unwrap();
        let template =
            fs::read_to_string(Path::new(FIXTURES).join(format!("{name}.json"))).unwrap();
        let path = self.workspace.to_str().unwrap();
        // Only the fixture workspace is variable. Quote it for the two wire
        // contexts (JSON string, and shell argument inside a JSON string).
        let quoted = if path
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/._-:".contains(&b))
        {
            path.to_owned()
        } else {
            format!("'{}'", path.replace('\'', "'\\''"))
        };
        let shell_json = serde_json::to_string(&quoted).unwrap();
        let expected = template
            .replace(
                "--workspace {WORKSPACE}",
                &format!("--workspace {}", &shell_json[1..shell_json.len() - 1]),
            )
            .replace("\"{WORKSPACE}\"", &json!(path).to_string());
        assert_eq!(stdout, expected, "{name} stdout");
        assert_eq!(o.status.code(), Some(exit), "{name} exit");
    }
    fn clear_trace(&self) {
        for f in ["hits", "log"] {
            let _ = fs::remove_file(self.root.join(f));
        }
        let _ = fs::remove_dir(self.root.join("claimed"));
    }
    fn golden(&self, row: &Value, verb: &str, name: &str, exit: i32) {
        self.clear_trace();
        let o = self.run(row, verb, verb != "stop");
        self.compare(&o, name, exit);
        assert!(
            !self.root.join("hits").exists()
                && !self.root.join("claimed").exists()
                && !self.root.join("next").exists()
        );
        assert_eq!(fs::read(self.state_path()).unwrap(), self.state(row));
        assert!(!self.root.join("lost").exists());
    }
    // The old row is already in the planner's selected state when the synchronous
    // shim swaps the disk image. A wrong saved scope always refuses in the
    // handler if the *preceding* identity check accepts the changed row.
    fn race(&self, old: &Value, changes: &[(&str, Value)], phase: &str) {
        let mut next = old.clone();
        next["contract_scope"] = json!("not-the-bound-scope");
        for (field, value) in changes {
            next[*field] = value.clone();
        }
        safe_pids(&next);
        self.clear_trace();
        write(&self.root.join("next"), self.state(&next));
        let o = self.run(old, "stop", false);
        let v = String::from_utf8_lossy(&o.stdout);
        assert_eq!(
            fs::read_to_string(self.root.join("hits")).unwrap_or_default(),
            "hit\n",
            "{v}"
        );
        assert!(self.root.join("claimed").is_dir() && !self.root.join("next").exists());
        self.compare(&o, phase, 1);
        assert_eq!(fs::read(self.state_path()).unwrap(), self.state(&next));
        assert!(!self.root.join("lost").exists());
    }
}
fn safe_pids(row: &Value) {
    if let Some(pid) = row.get("pane_pid") {
        assert!(pid.is_null() || pid.as_u64().is_some_and(|n| n >= 100_000_000));
    }
}

#[test]
fn legacy_live_and_descriptor_only() {
    let f = Fixture::new();
    f.spec();
    f.shim("live-tmux");
    let pid = std::process::id();
    let live = json!({"provider":"copilot","status":"running","model":"gpt-5","pane_pid":pid,"pane_birth_identity":process_birth_identity(pid).unwrap(),"pane_id":"%7","window":"worker"});
    f.golden(&live, "start", "live-start", 0);
    f.golden(&live, "restart", "live-restart", 0);
    f.shim("tmux");
    f.golden(
        &json!({"provider":"codex_tui","status":"stopped","explicit_stop":true}),
        "stop",
        "stopped",
        0,
    );
    f.golden(
        &json!({"provider":"unknown-seat","status":"running"}),
        "stop",
        "unknown",
        1,
    );
}
#[test]
fn paused_and_null_authority_rows() {
    let f = Fixture::new();
    f.binding();
    f.spec();
    let _socket = UnixListener::bind(f.root.join("s")).unwrap();
    let mut r = f.native();
    r["status"] = json!("paused");
    r.as_object_mut().unwrap().remove("contract_instance");
    // M3 can only reach the exact-scope refusal, never any physical stop.
    r["contract_scope"] = json!("not-the-bound-scope");
    f.golden(&r, "stop", "paused-stop", 1);
    f.golden(&r, "restart", "paused-restart", 1);
    r["contract_instance"] = Value::Null;
    f.golden(&r, "stop", "paused-stop", 1);
    r["status"] = json!("running");
    r["contract_scope"] = Value::Null;
    f.golden(&r, "stop", "scope", 1);
    r["contract_scope"] = json!(f.scope);
    r["status"] = json!("paused");
    r["contract_instance"] = json!("");
    f.race(&r, &[], "handler");
    f.race(&r, &carriers()[..1], "recheck");
}
#[test]
fn missing_authority_without_runtime_spec() {
    let f = Fixture::new();
    f.binding();
    let mut r = f.native();
    let _socket = UnixListener::bind(f.root.join("s")).unwrap();
    f.race(&r, &[], "handler");
    f.race(&r, &carriers()[..1], "handler");
    for k in ["native_endpoint", "native_pane"] {
        r.as_object_mut().unwrap().remove(k);
    }
    f.golden(&r, "stop", "no-proof", 1);
}
fn carriers() -> [(&'static str, Value); 7] {
    [
        ("status", json!("dead")),
        ("pane_id", json!("%9")),
        ("pane_pid", json!(100_000_007)),
        ("pane_birth_identity", json!("changed")),
        ("window", json!("elsewhere")),
        ("session_id", json!("other")),
        ("spawned_at", json!("2000-01-01T00:00:00Z")),
    ]
}
#[test]
fn recorded_native_omissions_and_fences() {
    let f = Fixture::new();
    f.binding();
    let _socket = UnixListener::bind(f.root.join("s")).unwrap();
    let r = f.native();
    f.race(&r, &[], "handler");
    f.race(&r, &carriers(), "handler");
    f.race(&r, &[("spawn_epoch", Value::Null)], "handler");
    for change in [
        ("provider", json!("claude_tui")),
        ("explicit_stop", json!(true)),
        ("contract_instance", json!("instance-b")),
        ("generation", json!(4)),
        ("dynamic_role_file", json!("new.md")),
        ("owner_team_id", json!("other")),
        ("spawn_epoch", json!(2)),
    ] {
        f.race(&r, &[change], "recheck");
    }
}
#[test]
fn partial_and_transition_rows_keep_carrier_fences() {
    let f = Fixture::new();
    f.binding();
    let _socket = UnixListener::bind(f.root.join("s")).unwrap();
    let mut r = f.native();
    r["contract_instance"] = json!("");
    f.race(&r, &[], "handler");
    for change in carriers() {
        f.race(&r, &[change], "recheck");
    }
    r.as_object_mut().unwrap().remove("contract_instance");
    f.race(&r, &[], "handler");
    f.race(&r, &carriers()[..1], "recheck");
    r["contract_instance"] = Value::Null;
    f.race(&r, &[], "handler");
    f.race(&r, &carriers()[..1], "recheck");
    for p in ["codex", "cursor_agent", "unknown-seat"] {
        let mut r = f.native();
        r["provider"] = json!(p);
        f.race(&r, &[], "handler");
        f.race(&r, &carriers()[..1], "recheck");
    }
}
