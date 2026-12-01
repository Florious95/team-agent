#![cfg(unix)]
#[path = "fixtures/wp_t9/mod.rs"]
mod fixture;
use fixture::{Case, write};
use serde_json::json;
use std::{fs, path::Path};
const U: &str = "<unset>";
const SID: &str = "75aaefb0-1dba-4b20-9000-410000000010";
fn has(a: &[String], key: &str) -> bool {
    a.iter().any(|v| v == key)
}
fn val<'a>(a: &'a [String], key: &str) -> &'a str {
    let i = a
        .iter()
        .position(|s| s == key)
        .unwrap_or_else(|| panic!("missing {key} in {a:?}"));
    &a[i + 1]
}
fn common_worker(c: &Case, r: &[String], id: &str) {
    assert_eq!(Path::new(&r[0]), c.ws);
    assert_eq!(Path::new(&r[1]), c.root.join("h"));
    assert_eq!(&r[2..5], [id, id, "t9"]);
    assert_eq!(Path::new(&r[5]), c.ws);
    assert_eq!(&r[8..10], [U, U]);
}
// All remaining worker argv items are flag/value pairs except Copilot's switches.
// Validate pair positions, not an unordered search for the same flags.
fn pairs(a: &[String], flags: &[&str]) {
    assert_eq!(a.len(), flags.len() * 2, "argv length: {a:?}");
    assert_eq!(
        a.iter().step_by(2).map(String::as_str).collect::<Vec<_>>(),
        flags
    );
}
fn mcp(c: &Case, path: &str, transport_key: &str) {
    assert_eq!(
        Path::new(path),
        c.ws.join(".team/runtime/mcp/t9/worker.json")
    );
    let value: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    let server = &value["mcpServers"]["team_orchestrator"];
    assert_eq!(server[transport_key], "stdio");
    assert_eq!(
        server["command"],
        json!(
            Path::new(env!("CARGO_BIN_EXE_team-agent"))
                .canonicalize()
                .unwrap()
        )
    );
    assert_eq!(server["args"], json!(["mcp-server", "--workspace", c.ws]));
    assert_eq!(server["env"]["TEAM_AGENT_ID"], "worker");
    assert_eq!(server["env"]["TEAM_AGENT_OWNER_TEAM_ID"], "t9");
}
fn cold(c: &Case, p: &str) {
    c.docs(&[("worker", p)]);
    let o = c.start();
    assert!(
        c.ws.join(".team/runtime/state.json").is_file(),
        "start {p}: {}",
        o.text
    );
    assert!(
        c.row("worker").is_object(),
        "no registered worker: {}",
        o.text
    )
}
fn restart(c: &Case, p: &str) -> Vec<String> {
    fs::remove_file(c.root.join(format!("records/{p}.worker"))).unwrap();
    let o = c.seat("start-agent", "worker", &["--allow-fresh"]);
    o.expect();
    let r = c.record(p, "worker");
    common_worker(c, &r, "worker");
    r
}
#[test]
fn copilot_launch_and_fork_refusal() {
    let c = Case::new();
    cold(&c, "copilot");
    let r = c.record("copilot", "worker");
    common_worker(&c, &r, "worker");
    mcp(
        &c,
        val(&r[15..], "--additional-mcp-config")
            .strip_prefix('@')
            .unwrap(),
        "transport",
    );
    let f = c.seat("fork-agent", "worker", &["--as", "copy", "--no-display"]);
    assert!(
        !f.ok && f.text.contains("native session fork is unverified"),
        "{}",
        f.text
    );
    assert!(c.row("copy").is_null());
    assert!(!c.root.join("records/copilot.copy").exists());
    c.seat("stop-agent", "worker", &[]).expect();
    let s = restart(&c, "copilot");
    mcp(
        &c,
        val(&s[15..], "--additional-mcp-config")
            .strip_prefix('@')
            .unwrap(),
        "transport",
    );
    pairs(
        &r[19..],
        &[
            "--allow-tool",
            "--additional-mcp-config",
            "--session-id",
            "-n",
            "-C",
            "--log-dir",
            "--log-level",
        ],
    );
    pairs(
        &s[19..],
        &["--allow-tool", "--additional-mcp-config", "--session-id"],
    );
    let log = c.ws.join(".team/logs/copilot/worker");
    assert!(
        r[15..].ends_with(
            &[
                "-n",
                "worker",
                "-C",
                c.ws.to_str().unwrap(),
                "--log-dir",
                log.to_str().unwrap(),
                "--log-level",
                "info"
            ]
            .map(String::from)
        ),
        "cold argv {:?}",
        &r[15..]
    );
    for flag in ["-n", "-C", "--log-dir", "--log-level"] {
        assert!(!has(&s[15..], flag), "single-seat has {flag}")
    }
    for rec in [&r, &s] {
        let a = &rec[15..];
        assert!(
            a.starts_with(
                &[
                    "--no-color",
                    "--no-auto-update",
                    "--no-remote",
                    "--disable-builtin-mcps",
                    "--allow-tool",
                    "team_orchestrator"
                ]
                .map(String::from)
            ),
            "base {a:?}"
        );
        assert_eq!(rec[11], "1");
        assert!(
            fs::read_to_string(Path::new(&rec[10]).join("AGENTS.md"))
                .unwrap()
                .contains("ROLE_MARKER_worker")
        );
        assert!(val(a, "--additional-mcp-config").contains("mcp"));
    }
}
#[test]
fn claude_launch_and_stored_resume() {
    let c = Case::new();
    cold(&c, "claude");
    let r = c.record("claude", "worker");
    common_worker(&c, &r, "worker");
    let a = &r[15..];
    assert_eq!(val(a, "--permission-mode"), "default");
    assert!(val(a, "--append-system-prompt").contains("ROLE_MARKER_worker"));
    pairs(
        a,
        &[
            "--permission-mode",
            "--append-system-prompt",
            "--mcp-config",
            "--session-id",
            "--name",
        ],
    );
    mcp(&c, val(a, "--mcp-config"), "type");
    assert_eq!(val(a, "--name"), "worker");
    let sid = val(a, "--session-id").to_owned();
    let path = c.root.join(format!("h/.claude/projects/t9/{sid}.jsonl"));
    write(&path, "{\"type\":\"user\"}\n");
    c.seat("stop-agent", "worker", &[]).expect();
    c.patch("worker",json!({"session_id":sid,"rollout_path":path,"capture_state":"captured","captured_via":"fs_watch","captured_at":"2026-01-01T00:00:00Z"}));
    let resumed = restart(&c, "claude");
    pairs(
        &resumed[15..],
        &[
            "--permission-mode",
            "--append-system-prompt",
            "--mcp-config",
            "--resume",
            "--name",
        ],
    );
    mcp(&c, val(&resumed[15..], "--mcp-config"), "type");
    assert_eq!(val(&resumed[15..], "--resume"), sid);
    assert!(!has(&resumed[15..], "--session-id"));
}
#[test]
fn pi_launch_fork_and_stored_resume() {
    let c = Case::new();
    cold(&c, "pi");
    let r = c.record("pi", "worker");
    common_worker(&c, &r, "worker");
    let a = &r[15..];
    pairs(
        a,
        &[
            "-e",
            "--append-system-prompt",
            "--session-dir",
            "--session-id",
            "--name",
        ],
    );
    assert_eq!(val(a, "--name"), "worker");
    assert!(Path::new(val(a, "--session-dir")).is_dir());
    let ext = val(a, "-e");
    assert!(Path::new(ext).is_file());
    assert!(val(a, "--append-system-prompt").contains("ROLE_MARKER_worker"));
    let row = c.row("worker");
    let now = row["spawned_at"].as_str().unwrap().to_owned();
    let dir = c.ws.join("history");
    let path = dir.join(format!("{SID}.jsonl"));
    let bytes = format!(
        "{}\n{}\n",
        json!({"type":"session","id":SID,"version":3,"timestamp":now,"cwd":c.ws}),
        json!({"type":"message","id":"abc12345","parentId":null,"timestamp":now,"message":{"role":"user","content":"fork marker"}})
    );
    write(&path, &bytes);
    let capture = json!({"session_id":SID,"rollout_path":path,"expected_session_id":SID,"capture_state":"captured","captured_via":"fs_watch","captured_at":now,"claude_projects_root":dir,"spawn_cwd":c.ws});
    c.patch("worker", capture.clone());
    let out = c.seat("fork-agent", "worker", &["--as", "copy", "--no-display"]);
    out.expect();
    let dst = c.row("copy");
    assert_ne!(dst["session_id"], SID);
    assert_ne!(dst["pane_id"], c.row("worker")["pane_id"]);
    let copy = fs::read_to_string(dst["rollout_path"].as_str().unwrap()).unwrap();
    assert!(copy.contains("fork marker"));
    assert_eq!(fs::read_to_string(&path).unwrap(), bytes);
    c.seat("stop-agent", "worker", &[]).expect();
    c.patch("worker", capture);
    let s = restart(&c, "pi");
    pairs(
        &s[15..],
        &[
            "-e",
            "--append-system-prompt",
            "--session-dir",
            "--session",
            "--name",
        ],
    );
    assert_eq!(val(&s[15..], "--session"), path.to_str().unwrap());
}
fn leader(p: &str) {
    let c = Case::new();
    let o = c.leader(p);
    o.expect();
    let r = c.record(p, "leader");
    assert_eq!(&r[2..5], [U, U, U]);
    assert_eq!(Path::new(&r[0]), c.ws);
    assert_eq!(Path::new(&r[1]), c.root.join("h"));
    assert_eq!(Path::new(&r[5]), c.ws);
    assert_eq!(r[6], if p == "claude" { "claude_code" } else { p });
    assert!(r[7] != U && !r[7].is_empty());
    let a = &r[15..];
    if p == "pi" {
        pairs(
            a,
            &[
                "-e",
                "--model",
                "--append-system-prompt",
                "--session-dir",
                "--session-id",
                "--name",
            ],
        );
        assert!(Path::new(val(a, "-e")).is_file());
        assert_eq!(val(a, "--model"), "anthropic/claude-sonnet-4-6");
        assert_eq!(val(a, "--name"), "leader");
    } else {
        assert!(
            a.ends_with(&["--matrix-tail".into(), "two words".into()]),
            "{a:?}"
        )
    }
    if p == "claude" {
        pairs(
            a,
            &["--mcp-config", "--append-system-prompt", "--matrix-tail"],
        );
        let m: serde_json::Value = serde_json::from_str(val(a, "--mcp-config")).unwrap();
        assert_eq!(
            m["mcpServers"]["team_orchestrator"]["env"]["TEAM_AGENT_ID"],
            "leader"
        )
    }
    if p == "codex" {
        let config = &a[..a.len() - 2];
        assert!(config.chunks_exact(2).all(|v| v[0] == "-c"));
        let keys: Vec<_> = config
            .iter()
            .skip(1)
            .step_by(2)
            .map(|v| v.split_once('=').unwrap().0)
            .collect();
        assert_eq!(
            keys,
            [
                "mcp_servers.team_orchestrator.command",
                "mcp_servers.team_orchestrator.args",
                "mcp_servers.team_orchestrator.env.TEAM_AGENT_WORKSPACE",
                "mcp_servers.team_orchestrator.env.TEAM_AGENT_ID",
                "mcp_servers.team_orchestrator.env.TEAM_AGENT_OWNER_TEAM_ID",
                "mcp_servers.team_orchestrator.env.TEAM_AGENT_AUTH_MODE",
                "mcp_servers.team_orchestrator.env.TEAM_AGENT_TEAM_ID",
                "mcp_servers.team_orchestrator.env.TEAM_AGENT_MCP_LEADER_UUID",
                "developer_instructions"
            ]
        );
    }
    if matches!(p, "copilot" | "grok") {
        assert_eq!(a, ["--matrix-tail", "two words"])
    }
    if p == "copilot" {
        assert_eq!(r[11], "1")
    }
}
#[test]
fn claude_leader() {
    leader("claude")
}
#[test]
fn pi_leader() {
    leader("pi")
}
#[test]
fn copilot_leader() {
    leader("copilot")
}
#[test]
fn codex_leader() {
    leader("codex")
}
#[test]
fn grok_leader() {
    leader("grok")
}
#[test]
fn kiro_leader_refuses() {
    let c = Case::new();
    let o = c.cli(&["kiro", "--json"]);
    let v: serde_json::Value = serde_json::from_str(&o.text).unwrap();
    assert_eq!(v["ok"], false);
    assert_eq!(v["reason"], "kiro_leader_not_admitted");
    assert_eq!(v["capability"], "leader_launch");
    assert_eq!(fs::read_dir(c.root.join("records")).unwrap().count(), 0)
}
#[cfg(target_os = "macos")]
#[test]
fn native_kiro_env_and_config_at_launch() {
    let mut c = Case::new();
    let (r, cfg) = c.native_receipt("kiro", "kiro-cli");
    assert_eq!(Path::new(&r[0]), c.ws);
    assert_eq!(r[12], "tui");
    let a = &r[15..];
    assert_eq!(
        a,
        [
            "chat",
            "--agent",
            &a[2],
            "--require-mcp-startup",
            "--model",
            "mock"
        ]
    );
    assert!(!a[2].is_empty());
    let config: serde_json::Value = serde_json::from_str(&cfg).unwrap();
    assert_eq!(config["name"], a[2]);
    assert!(
        cfg.contains("ROLE_MARKER_worker") && cfg.contains("mcpServers"),
        "{cfg}"
    );
}
#[cfg(target_os = "macos")]
#[test]
fn native_grok_env_and_config_at_launch() {
    let mut c = Case::new();
    let (r, cfg) = c.native_receipt("grok", "grok");
    assert_eq!(Path::new(&r[0]), c.ws);
    assert_eq!(&r[13..15], [U, U]);
    let a = &r[15..];
    assert_eq!(
        a,
        [
            "--model",
            "mock",
            "--cwd",
            c.ws.to_str().unwrap(),
            "--leader-socket",
            &a[5]
        ]
    );
    assert!(a[5].ends_with(".sock"));
    assert!(
        cfg.contains("fixture_marker")
            && cfg.contains("unchanged")
            && cfg.contains("contract-mcp")
            && cfg.contains("worker"),
        "{cfg}"
    );
}
#[test]
fn historical_codex_refused() {
    let c = Case::new();
    c.historical("codex", false);
    let o = c.seat("reset-agent", "old", &["--discard-session"]);
    assert!(!o.ok && o.text.contains("legacy codex seat"), "{}", o.text);
    assert!(!c.ws.join(".team/runtime/mcp/t9/old.json").exists());
    assert!(!c.root.join("records/codex.old").exists())
}
#[test]
fn historical_grok_teardown() {
    let c = Case::new();
    c.historical("grok", true);
    let prior = c.row("old");
    let old_pane = prior["pane_id"].as_str().unwrap();
    let peer = c.row("peer")["pane_id"].clone();
    let before = c.live_panes();
    assert!(before.iter().any(|id| id == old_pane));
    assert!(before.iter().any(|id| Some(id.as_str()) == peer.as_str()));
    c.seat("stop-agent", "old", &[]).expect();
    assert_eq!(c.row("old")["status"], "stopped");
    c.seat(
        "remove-agent",
        "old",
        &["--confirm", "--from-spec", "--force"],
    )
    .expect();
    assert!(c.row("old").is_null());
    assert_eq!(c.row("peer")["pane_id"], peer);
    let after = c.live_panes();
    assert!(!after.iter().any(|id| id == old_pane));
    assert!(after.iter().any(|id| Some(id.as_str()) == peer.as_str()));
    let spec = team_agent::model::yaml::loads(
        &fs::read_to_string(c.ws.join(".team/runtime/t9/team.spec.yaml")).unwrap(),
    )
    .unwrap();
    assert!(
        !spec
            .get("agents")
            .unwrap()
            .as_list()
            .unwrap()
            .iter()
            .any(|row| row.get("id").and_then(|x| x.as_str()) == Some("old"))
    );
    assert!(!c.root.join("records/grok.old").exists())
}
#[test]
fn paused_grok_uses_native_route() {
    let c = Case::new();
    c.docs(&[("worker", "grok")]);
    let path = c.ws.join("agents/worker.md");
    let doc = fs::read_to_string(&path)
        .unwrap()
        .replace("provider: grok", "provider: grok\npaused: true");
    write(&path, doc);
    let o = c.start();
    assert!(!o.ok);
    let outcome: serde_json::Value = serde_json::from_str(&o.text).unwrap();
    assert_eq!(outcome["error"], "all configured native roles are paused");
    assert_eq!(outcome["status"], "no_eligible_agents");
    assert_eq!(
        outcome["skipped"],
        json!([{"agent":"worker","reason":"paused"}])
    );
    let compiled = team_agent::compiler::compile_team(&c.ws).unwrap();
    let seat = &compiled.get("agents").unwrap().as_list().unwrap()[0];
    assert_eq!(
        seat.get("provider").and_then(|v| v.as_str()),
        Some("grok_build")
    );
    assert_eq!(fs::read_dir(c.root.join("calls")).unwrap().count(), 0);
    for p in ["state.json", "mcp", "provider-env"] {
        assert!(!c.ws.join(".team/runtime").join(p).exists())
    }
}
