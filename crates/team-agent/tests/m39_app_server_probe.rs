//! M39 · backend:providers/a-codex-app-server-leader-is-attached-only-after-its-socket-server-and-thread-are-verified
//! and backend:leader/attach-app-server-leader-binds-a-verified-codex-app-server-thread-as-the-leader-channel.
//!
//! Facts from STAGE1_CODEX_PROBE.md (codex 0.179.0, §2/§8):
//! - `thread/resume` loads and subscribes a thread and auto-runs queued `codex queue` input,
//!   so a liveness probe must use read-only evidence (`thread/loaded/list`, `thread/read`).
//! - `userAgent` echoes the caller's own `clientInfo.name`; it is shape, not identity.
//! - `thread <id> already has an active writer` means the thread lives elsewhere.
//! - A busy `turn/start` succeeds and steers; it is never a busy signal.
//!
//! Hermetic: a fake app-server on a private Unix socket (`app_server_test_support`), and the
//! shipped binary with a cleared environment, a private HOME and cwd. No real Codex.
#![cfg(unix)]
#![allow(dead_code, clippy::expect_used, clippy::panic, clippy::unwrap_used)]

#[path = "../src/app_server_test_support.rs"]
mod app_server_test_support;

use app_server_test_support::{FakeAppServer, FakeAppServerScript};
use serde_json::{json, Value};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use team_agent::codex_app_server::attach_probe;

const THREAD: &str = "01a2977d-d57d-7e83-81f1-0d7882813b36";
const SESSION: &str = "01a2977d-d57d-7e83-81f1-0d7882813b36";
/// Methods that load, subscribe, consume a queue, or change a turn. A probe sends none of them.
const WRITES: &[&str] = &[
    "thread/resume",
    "thread/start",
    "thread/fork",
    "turn/start",
    "turn/steer",
    "turn/interrupt",
    "thread/inject_items",
    "thread/queue/add",
    "thread/queue/start",
    "thread/unsubscribe",
];

fn fake(tag: &str, edit: impl FnOnce(&mut FakeAppServerScript)) -> FakeAppServer {
    let mut script = FakeAppServerScript::happy(THREAD, SESSION, "/tmp/m39-probe-cwd");
    edit(&mut script);
    FakeAppServer::start(&format!("m39{tag}"), script)
}

fn writes(server: &FakeAppServer) -> Vec<String> {
    server
        .methods()
        .into_iter()
        .filter(|m| WRITES.contains(&m.as_str()))
        .collect()
}

#[test]
fn probe_binds_from_read_only_evidence_and_never_resumes_the_thread() {
    let server = fake("ro", |_| {});
    let binding = attach_probe(server.endpoint(), THREAD).expect("a loaded thread binds");
    assert_eq!(binding.thread_id, THREAD);
    assert_eq!(binding.session_id, SESSION);
    assert_eq!(binding.cwd, "/tmp/m39-probe-cwd");
    assert!(
        writes(&server).is_empty(),
        "a probe must not load, subscribe or drain the thread; methods={:?}",
        server.methods()
    );
}

#[test]
fn probe_binds_even_where_resume_would_be_refused() {
    // The real server owns the thread; a resume would be a write and is refused here.
    let server = fake("noresume", |s| {
        s.resume_error = Some("M39 fixture: resume is a write".into())
    });
    let binding = attach_probe(server.endpoint(), THREAD);
    assert!(
        binding.is_ok(),
        "read-only evidence suffices; got {:?}; methods={:?}",
        binding.err().map(|e| e.to_string()),
        server.methods()
    );
}

#[test]
fn user_agent_is_reply_shape_not_codex_identity() {
    // codex 0.179.0: "<first client's name>/0.179.0 (...) (<this client's name>; <ver>)".
    let other = "gui-client/0.179.0 (Mac OS 26.5.1; arm64) xterm-256color (desk; 1.0)";
    let server = fake("ua", |s| s.user_agent = Some(other.into()));
    let probe = attach_probe(server.endpoint(), THREAD);
    assert!(
        probe.is_ok(),
        "a non-empty userAgent without the word codex is still a valid reply; got {:?}",
        probe.err().map(|e| e.to_string())
    );
    let missing = fake("noua", |s| s.user_agent = None);
    let error = attach_probe(missing.endpoint(), THREAD).expect_err("missing userAgent");
    assert_eq!(error.code(), "protocol_mismatch_missing_user_agent");
}

#[test]
fn a_thread_not_loaded_on_this_server_is_reported_without_resuming_it() {
    let server = fake("absent", |s| s.loaded = false);
    let probe = attach_probe(server.endpoint(), THREAD);
    let error = probe.expect_err("a thread this server has not loaded is not bound");
    assert_eq!(error.code(), "thread_not_live", "{error}");
    assert!(
        writes(&server).is_empty(),
        "probing must not load the thread on this server; methods={:?}",
        server.methods()
    );
}

#[test]
fn a_world_writable_socket_is_refused_before_any_frame() {
    let server = fake("ww", |_| {});
    fs::set_permissions(server.path(), fs::Permissions::from_mode(0o777)).unwrap();
    let error = attach_probe(server.endpoint(), THREAD).expect_err("world-writable socket");
    assert_eq!(error.code(), "socket_ownership_invalid");
    assert!(
        server.methods().is_empty(),
        "no frame before ownership; {:?}",
        server.methods()
    );
}

// ---------------------------------------------------------------------------
// CLI: an owner whose thread is held by another writer is live-or-unknown.

const TEAM: &str = "team-m39";
const OLD_THREAD: &str = "01a29780-ff38-7963-b434-e434858f1f6b";

struct Case {
    root: PathBuf,
    ws: PathBuf,
    home: PathBuf,
}

impl Drop for Case {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

impl Case {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let root = PathBuf::from(format!("/tmp/m39p-{}-{tag}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for dir in ["w/.team/runtime", "h/.team-agent/leaders"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        let ws = root.join("w").canonicalize().unwrap();
        Self {
            home: root.join("h"),
            root,
            ws,
        }
    }

    fn state(&self) -> PathBuf {
        self.ws.join(".team/runtime/state.json")
    }

    /// An app-server owner recorded at `socket`/`OLD_THREAD`, exactly as attach writes it.
    fn seed_app_server_owner(&self, socket: &str) -> Vec<u8> {
        let app = json!({"socket": socket, "thread_id": OLD_THREAD, "session_id": OLD_THREAD,
            "cwd": self.ws, "cli_version": "0.179.0", "bound_at": "2026-12-21T00:00:00Z",
            "source": "app-server"});
        let state = json!({"active_team_key": TEAM, "teams": {TEAM: {
            "team_key": TEAM, "agents": {}, "owner_epoch": 1,
            "team_owner": {"provider": "codex", "transport_kind": "codex_app_server", "owner_epoch": 1,
                "claimed_at": "2026-12-21T00:00:00Z", "claimed_via": "attach-app-server-leader",
                "os_user": "fixture", "app_server": app},
            "leader_receiver": {"status": "attached", "mode": "codex_app_server",
                "transport_kind": "codex_app_server", "provider": "codex", "owner_epoch": 1,
                "app_server": app}}}});
        let bytes = serde_json::to_vec_pretty(&state).unwrap();
        fs::write(self.state(), &bytes).unwrap();
        bytes
    }

    fn seed_vacant(&self) {
        let state =
            json!({"active_team_key": TEAM, "teams": {TEAM: {"team_key": TEAM, "agents": {}}}});
        fs::write(self.state(), serde_json::to_vec_pretty(&state).unwrap()).unwrap();
    }

    fn cli(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_team-agent"))
            .env_clear()
            .env("HOME", &self.home)
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .env("TMPDIR", &self.root)
            .env("TMUX_TMPDIR", &self.root)
            .env("TEAM_AGENT_TEST_TMP", &self.root)
            .current_dir(&self.ws)
            .args(args)
            .output()
            .expect("run team-agent")
    }

    fn attach(&self, socket: &str, confirm: bool) -> (Output, Value) {
        let ws = self.ws.to_str().unwrap();
        let mut args = vec![
            "attach-app-server-leader",
            "--workspace",
            ws,
            "--team",
            TEAM,
            "--socket",
            socket,
            "--thread-id",
            THREAD,
            "--json",
        ];
        if confirm {
            args.push("--confirm");
        }
        let out = self.cli(&args);
        let value = serde_json::from_slice(&out.stdout)
            .or_else(|_| serde_json::from_slice(&out.stderr))
            .unwrap_or_else(|_| {
                json!({"stdout": String::from_utf8_lossy(&out.stdout),
                "stderr": String::from_utf8_lossy(&out.stderr)})
            });
        (out, value)
    }
}

#[test]
fn an_owner_thread_held_by_another_writer_is_not_replaced_without_confirm() {
    let case = Case::new("writer");
    // The recorded owner's socket answers, but its thread is held by another writer process.
    let old = fake("oldowner", |s| {
        s.thread_id = OLD_THREAD.into();
        s.session_id = OLD_THREAD.into();
        s.loaded = false;
        s.writer_elsewhere = true;
    });
    let new = fake("newowner", |_| {});
    let before = case.seed_app_server_owner(old.endpoint());
    let (out, value) = case.attach(new.endpoint(), false);
    assert_eq!(
        value["reason"],
        "force_confirm_required",
        "an owner whose thread lives in another writer is live-or-unknown, never proven dead; \
         exit={:?} payload={value} old_owner_methods={:?}",
        out.status.code(),
        old.methods()
    );
    assert_eq!(out.status.code(), Some(1), "payload={value}");
    assert_eq!(
        fs::read(case.state()).unwrap(),
        before,
        "a refusal leaves state byte-identical"
    );
    assert!(
        !old.methods().iter().any(|m| m == "thread/resume"),
        "the owner check must not resume the old owner's thread; {:?}",
        old.methods()
    );
    let (out, value) = case.attach(new.endpoint(), true);
    assert_eq!(
        value["status"], "claimed",
        "--confirm takes over; payload={value}"
    );
    assert_eq!(out.status.code(), Some(0));
    assert!(
        writes(&new).is_empty(),
        "attach binds read-only; {:?}",
        new.methods()
    );
}

#[test]
fn a_legacy_attach_stores_only_and_never_drives_the_thread() {
    let case = Case::new("legacy");
    let server = fake("legacy", |_| {});
    case.seed_vacant();
    let (_, value) = case.attach(server.endpoint(), false);
    assert_eq!(value["status"], "claimed", "vacant team: payload={value}");
    let out = case.cli(&[
        "send",
        "leader",
        "--team",
        TEAM,
        "--detail",
        "--json",
        "M39_LEGACY_ATTACH",
    ]);
    let receipt: Value = serde_json::from_slice(&out.stdout).unwrap_or(Value::Null);
    assert!(
        receipt.is_object() && !receipt.to_string().contains("usage error"),
        "a real send outcome, not a usage error: {receipt} {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_ne!(
        receipt["live"], true,
        "a legacy attach is not a verified follow-up target: {receipt}"
    );
    for forbidden in [
        "turn/start",
        "turn/steer",
        "thread/inject_items",
        "thread/queue/add",
    ] {
        assert!(
            !server.methods().iter().any(|m| m == forbidden),
            "legacy attach must not drive {forbidden}; methods={:?} receipt={receipt}",
            server.methods()
        );
    }
}
