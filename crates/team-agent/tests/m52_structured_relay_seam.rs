//! M52 PR0 · the three opt-in structured worker ids at the public seams they share:
//! backend:providers/a-role-documents-provider-name-routes-its-teammate-to-a-contract-leaf-or-the-legacy-runtime
//! and backend:terminal/structured-channel.
//!
//! `grok_acp`, `cursor_acp` and `claude_stream` are selected by exact name only, keep every
//! existing name on its old route, and with no running relay only store mail. The existing
//! `codex_app_server` worker is the control. Classifier rows live in the M41 truth table.
#![cfg(unix)]
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]
#[path = "support/temp_workspace.rs"]
mod temp_workspace;

use serde_json::{json, Value};
use std::{fs, os::unix::fs::PermissionsExt, process::Command};
use team_agent::cli::QuickStartArgs;
use team_agent::contract_runtime::config::{read_team_with_user_source, ConfigError, RuntimeFamily, TeamConfig};
use team_agent::model::yaml::Value as Yaml;
use temp_workspace::TempWorkspace;

const IDS: [&str; 3] = ["grok_acp", "cursor_acp", "claude_stream"];

struct Roster {
    _ws: TempWorkspace,
    args: QuickStartArgs,
}

/// A roster of (seat, front matter) pairs under a team that asks for high effort.
fn roster(seats: &[(&str, &str)]) -> Roster {
    let ws = TempWorkspace::new("m52", "seam");
    let args = QuickStartArgs {
        workspace: ws.path().to_path_buf(),
        agents_dir: ws.join("roles"),
        name: None,
        team_id: None,
        yes: false,
        json: true,
        detail: false,
        backend: None,
    };
    fs::create_dir_all(args.agents_dir.join("agents")).unwrap();
    fs::write(args.agents_dir.join("TEAM.md"), "---\nname: demo\nprovider_effort: high\n---\nA bounded task.\n").unwrap();
    for (seat, front) in seats {
        fs::write(args.agents_dir.join(format!("agents/{seat}.md")), format!("---\n{front}---\nDuties.\n")).unwrap();
    }
    Roster { _ws: ws, args }
}

fn read(r: &Roster) -> Result<Option<TeamConfig>, ConfigError> {
    let out = read_team_with_user_source(&r.args, || Ok(None));
    for path in [".team", ".codex", ".grok", ".cursor", ".claude"] {
        assert!(!r.args.workspace.join(path).exists(), "reading a roster creates nothing: {path}");
    }
    out
}

fn refusal(front: &str, backend: Option<&str>) -> ConfigError {
    let mut r = roster(&[("w", front)]);
    r.args.backend = backend.map(Into::into);
    match read(&r) {
        Err(error) => error,
        Ok(config) => panic!("{front:?} must be refused, got {:?}", config.map(|c| c.members)),
    }
}

#[test]
fn each_exact_id_selects_its_own_contract_leaf() {
    for id in IDS {
        let r = roster(&[("w", &format!("provider: {id}\nmodel: m1\n"))]);
        let config = read(&r).unwrap_or_else(|e| panic!("{id}: {e}")).unwrap_or_else(|| panic!("{id}: legacy route"));
        assert_eq!((config.members[0].provider.as_str(), config.members[0].runtime), (id, RuntimeFamily::Contract));
        assert_eq!(config.roles[0].provider.as_str(), id);
    }
}

#[test]
fn case_and_blank_variants_are_recognised_and_refused() {
    for id in IDS {
        for variant in [id.to_uppercase(), format!("{id} "), format!(" {id}")] {
            match refusal(&format!("provider: \"{variant}\"\nmodel: m1\n"), None) {
                ConfigError::Invalid { field, .. } => assert_eq!(field, "provider", "{variant:?}"),
                other => panic!("{variant:?}: {other}"),
            }
        }
    }
}

#[test]
fn existing_names_keep_their_route_beside_the_new_ids() {
    let old = [
        ("grok", "grok_build", RuntimeFamily::Contract),
        ("grok_build", "grok_build", RuntimeFamily::Contract),
        ("cursor", "cursor", RuntimeFamily::Contract),
        ("cursor-agent", "cursor", RuntimeFamily::Contract),
        ("agent", "cursor", RuntimeFamily::Contract),
        ("claude_tui", "claude_tui", RuntimeFamily::Contract),
        ("claude", "claude", RuntimeFamily::Legacy),
        ("claude-code", "claude-code", RuntimeFamily::Legacy),
    ];
    for id in IDS {
        for (name, provider, runtime) in old {
            let (new, front) = (format!("provider: {id}\nmodel: m1\n"), format!("provider: {name}\nmodel: m1\n"));
            let config = read(&roster(&[("new", &new), ("old", &front)]))
                .unwrap_or_else(|e| panic!("{id} beside {name}: {e}")).expect("contract roster");
            let member = config.members.iter().find(|m| m.id.as_str() == "old").expect("old seat listed");
            assert_eq!((member.provider.as_str(), member.runtime), (provider, runtime), "{name} beside {id}");
        }
    }
}

#[test]
fn the_new_ids_follow_the_contract_admission_rules() {
    for id in IDS {
        for (front, needle) in [
            ("model: m1\nargs: [\"--x\"]\n", "unregistered native arguments"),
            ("model: m1\nauth_mode: compatible_api\n", "existing subscription"),
            ("", "model"),
        ] {
            let text = refusal(&format!("provider: {id}\n{front}"), None).to_string();
            assert!(text.contains(needle), "{id} {front:?}: {text}");
        }
        let r = roster(&[("w", &format!("provider: {id}\nmodel: m1\ncli_args: [\"--x\"]\n"))]);
        let config = read(&r).unwrap_or_else(|e| panic!("{id} takes unmanaged cli_args: {e}")).expect("contract roster");
        assert_eq!(serde_json::to_value(&config.roles[0]).unwrap()["cli_args"], json!(["--x"]), "{id}");
        let text = refusal(&format!("provider: {id}\nmodel: m1\n"), Some("conpty")).to_string();
        assert!(text.contains("tmux"), "{id}: {text}");
    }
}

#[test]
fn the_compiler_keeps_the_id_and_drops_the_team_effort() {
    for id in IDS {
        let r = roster(&[("w", &format!("provider: {id}\nmodel: m1\n"))]);
        let spec = team_agent::compiler::compile_team(&r.args.agents_dir).unwrap_or_else(|e| panic!("{id}: {e}"));
        let worker = &spec.get("agents").and_then(Yaml::as_list).unwrap()[0];
        assert_eq!(worker.get("provider").and_then(Yaml::as_str), Some(id));
        assert!(worker.get("effort").is_none(), "{id} must not inherit provider_effort");
    }
}

/// Send to a seat whose relay is gone, with a recording tmux on PATH.
fn send_without_relay(id: &str) -> (Value, String) {
    let ws = TempWorkspace::new("m52", "gate");
    let bin = ws.join("bin");
    fs::create_dir_all(ws.join(".team/runtime")).unwrap();
    fs::create_dir(&bin).unwrap();
    let tmux = bin.join("tmux");
    fs::write(&tmux, "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"${0%/*}/tmux.log\"\nexit 1\n").unwrap();
    fs::set_permissions(&tmux, fs::Permissions::from_mode(0o755)).unwrap();
    let seat = json!({"provider": id, "contract_provider": id, "contract_instance": "m52", "status": "running",
        "window": "echo", "pane_id": "%3", "pane_pid": 99_999_999,
        id: {"v": 1, "generation": "0123456789abcdef0123456789abcdef", "socket": "/nonexistent/m52.rpc"}});
    let state = json!({"active_team_key": "current", "teams": {"current": {"team_key": "current",
        "team_id": "current", "status": "running", "tmux_socket": "/nonexistent/m52.sock",
        "session_name": "team-current", "agents": {"echo": seat}}}});
    fs::write(ws.join(".team/runtime/state.json"), state.to_string()).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_team-agent"))
        .env_clear()
        .env("HOME", ws.path())
        .env("PATH", &bin)
        .env("TMPDIR", ws.path())
        .env("TEAM_AGENT_TEST_TMP", ws.path())
        .current_dir(ws.path())
        .args(["send", "--team", "current", "--detail", "--json", "echo", "m52 stored mail"])
        .output()
        .unwrap();
    let receipt = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|_| panic!("{id}: {}", String::from_utf8_lossy(&out.stderr)));
    (receipt, fs::read_to_string(bin.join("tmux.log")).unwrap_or_default())
}

#[test]
fn a_seat_without_its_relay_only_stores_mail_and_never_types() {
    let (control, _) = send_without_relay("codex_app_server");
    for id in IDS {
        let (receipt, tmux) = send_without_relay(id);
        assert!(receipt["stored"] == true && receipt["live"] == false, "{id}: {receipt}");
        assert_eq!(receipt["delivery_error"], format!("{id}: missing generation or recipient not running"), "{receipt}");
        assert_eq!(receipt["submission"], control["submission"], "{id} reports like the existing relay worker: {receipt}");
        for key in ["send-keys", "paste-buffer", "load-buffer", "set-buffer"] {
            assert!(!tmux.contains(key), "{id} fell back to the terminal: {tmux}");
        }
    }
}
