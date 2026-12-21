//! M39 · backend:leader/external-conversation-receiver (negatives and usage boundary).
//!
//! Environment, thread ids, tool metadata and the skill text are not authorization: without a
//! verified pairing nothing is pushed with `codex queue`, and a legacy app-server attach is never
//! upgraded into an external-app delivery. Team Agent never writes into the user's Pi directory
//! on its own; the plain-Pi extension is opt-in. The skill gives one concise pairing example and
//! the Pi `"exposure":"direct"` requirement (STAGE1_CODEX_PROBE.md §6–§7).
//! Spelling follows CORE_API_CONTRACT.md (core 493e0fd8). Positive pairing against real
//! codex 0.179.0 / Pi 1.8.0 is the offline `structured` lane (`pi-pair`, `codex-pair-uds`).
#![cfg(unix)]
#![allow(dead_code, clippy::expect_used, clippy::panic, clippy::unwrap_used)]

#[path = "../src/app_server_test_support.rs"]
mod app_server_test_support;

use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

const THREAD: &str = "01a29790-7b47-7b43-a51c-1fb6f743a4c5";
const RECORDER: &str = "#!/bin/sh\nprintf '%s %s\\n' \"$(basename \"$0\")\" \"$*\" >> \"$(dirname \"$0\")/calls.log\"\nexit 0\n";

struct Case {
    root: PathBuf,
    ws: PathBuf,
    home: PathBuf,
    bin: PathBuf,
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
        let root = PathBuf::from(format!("/tmp/m39x-{}-{tag}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for dir in [
            "w/.team/runtime",
            "h/.pi/agent",
            "h/.team-agent/leaders",
            "b",
            "codex-home",
            "pi-dir",
        ] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        fs::write(
            root.join("h/.pi/agent/settings.json"),
            "{\"quietStartup\":true}",
        )
        .unwrap();
        fs::write(root.join("pi-dir/settings.json"), "{}").unwrap();
        let bin = root.join("b");
        for tool in ["codex", "pi", "tmux"] {
            fs::write(bin.join(tool), RECORDER).unwrap();
            fs::set_permissions(bin.join(tool), fs::Permissions::from_mode(0o755)).unwrap();
        }
        let ws = root.join("w").canonicalize().unwrap();
        Self {
            home: root.join("h"),
            bin,
            ws,
            root,
        }
    }

    fn cli(&self, args: &[&str], extra: &[(&str, &str)]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_team-agent"));
        command
            .env_clear()
            .env("HOME", &self.home)
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", self.bin.display()),
            )
            .env("TMPDIR", &self.root)
            .env("TEAM_AGENT_TEST_TMP", &self.root)
            .current_dir(&self.ws)
            .args(args);
        for (k, v) in extra {
            command.env(k, v);
        }
        command.output().unwrap()
    }

    fn calls(&self) -> String {
        fs::read_to_string(self.bin.join("calls.log")).unwrap_or_default()
    }

    /// A Codex conversation's shell environment, as codex 0.179.0 sets it.
    fn codex_shell(&self) -> Vec<(&'static str, String)> {
        vec![
            ("CODEX_THREAD_ID", THREAD.into()),
            ("CODEX_SESSION_ID", THREAD.into()),
            ("CODEX_TOOL_CALL_ID", "call_m39".into()),
            (
                "CODEX_HOME",
                self.root.join("codex-home").display().to_string(),
            ),
        ]
    }
}

fn tree(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut out = BTreeMap::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(next) = stack.pop() {
        for entry in fs::read_dir(&next).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else {
                out.insert(
                    path.strip_prefix(dir).unwrap().display().to_string(),
                    fs::read(&path).unwrap_or_default(),
                );
            }
        }
    }
    out
}

#[test]
fn an_inherited_codex_thread_id_is_not_a_pairing() {
    let case = Case::new("envonly");
    let state = json!({"active_team_key": "t", "teams": {"t": {"team_key": "t", "agents": {}}}});
    fs::write(case.ws.join(".team/runtime/state.json"), state.to_string()).unwrap();
    let env = case.codex_shell();
    let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let out = case.cli(
        &[
            "send",
            "leader",
            "--team",
            "t",
            "--detail",
            "--json",
            "M39_ENV_ONLY",
        ],
        &env,
    );
    let receipt: Value = serde_json::from_slice(&out.stdout).unwrap_or(Value::Null);
    assert!(
        receipt.is_object() && !receipt.to_string().contains("usage error"),
        "a real send outcome, not a usage error: {receipt} {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_ne!(
        receipt["live"], true,
        "no pairing, no live delivery: {receipt}"
    );
    assert!(
        !case.calls().lines().any(|l| l.starts_with("codex queue")),
        "an environment claim never triggers `codex queue`: {}",
        case.calls()
    );
}

#[test]
fn a_legacy_attach_is_not_upgraded_into_an_external_app_delivery() {
    let case = Case::new("legacy");
    let state = json!({"active_team_key": "t", "teams": {"t": {"team_key": "t", "agents": {}}}});
    fs::write(case.ws.join(".team/runtime/state.json"), state.to_string()).unwrap();
    let server = app_server_test_support::FakeAppServer::start(
        "m39xlegacy",
        app_server_test_support::FakeAppServerScript::happy(
            THREAD,
            THREAD,
            case.ws.to_str().unwrap(),
        ),
    );
    let ws = case.ws.display().to_string();
    let attach = case.cli(
        &[
            "attach-app-server-leader",
            "--workspace",
            &ws,
            "--team",
            "t",
            "--socket",
            server.endpoint(),
            "--thread-id",
            THREAD,
            "--json",
        ],
        &[],
    );
    assert!(
        attach.status.success(),
        "{}",
        String::from_utf8_lossy(&attach.stdout)
    );
    let env = case.codex_shell();
    let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let out = case.cli(
        &[
            "send",
            "leader",
            "--team",
            "t",
            "--detail",
            "--json",
            "M39_LEGACY_UPGRADE",
        ],
        &env,
    );
    let receipt: Value = serde_json::from_slice(&out.stdout).unwrap_or(Value::Null);
    assert!(
        receipt.is_object() && !receipt.to_string().contains("usage error"),
        "a real send outcome, not a usage error: {receipt} {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_ne!(receipt["live"], true, "{receipt}");
    assert!(
        !case.calls().lines().any(|l| l.starts_with("codex queue")),
        "{}",
        case.calls()
    );
    assert!(
        !server
            .methods()
            .iter()
            .any(|m| m == "thread/queue/add" || m == "turn/start"),
        "{:?}",
        server.methods()
    );
}

#[test]
fn team_agent_never_writes_into_the_users_pi_directories() {
    let case = Case::new("pidir");
    let pi_dir = case.root.join("pi-dir").display().to_string();
    let before = (
        tree(&case.home.join(".pi")),
        tree(&case.root.join("pi-dir")),
    );
    for args in [
        vec!["pi", "--mode", "rpc", "--host", "process"],
        vec!["pi", "--", "--mode", "rpc"],
        vec!["structured", "pi-extension"],
        vec!["pair-leader", "pi"],
        vec!["doctor", "--json"],
        vec!["leaders", "--json"],
        vec!["status", "--json"],
    ] {
        let _ = case.cli(&args, &[("PI_CODING_AGENT_DIR", &pi_dir)]);
        let _ = case.cli(&args, &[]);
    }
    let after = (
        tree(&case.home.join(".pi")),
        tree(&case.root.join("pi-dir")),
    );
    assert_eq!(
        before, after,
        "the in-process Pi extension and mcp.json are opt-in only"
    );
}

#[test]
fn the_skill_states_the_plain_pi_direct_exposure_boundary() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../skills/team-agent/SKILL.md");
    let flat: String = fs::read_to_string(&path)
        .unwrap()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    assert!(flat.contains("\"exposure\":\"direct\"") || flat.contains("\"exposure\": \"direct\""),
        "plain Pi needs `\"exposure\":\"direct\"` in mcp.json for direct Team tools; codemode is not direct");
    for spelling in [
        "team-agent pair-leader codex",
        "team-agent pair-leader pi",
        "team-agent structured pi-extension > ./pi-inbound.ts",
        "pi --mode rpc -e ./pi-inbound.ts",
    ] {
        assert!(
            flat.contains(spelling),
            "the skill gives the published spelling `{spelling}`"
        );
    }
}
