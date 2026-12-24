//! B0 CLI byte contracts. For other targets, include `fixtures/wp_t7/harness.rs`:
//! `Group::load(golden_path)`, `Sandbox::new()` (seed via `workspace()`),
//! `group.check(&sandbox, argv)`, `group.finish()`. Each row is a separate process;
//! a literal `""` is an argument, not an omitted value. See the harness header.
//! These fixtures pin the Unix CLI and its path spelling on macOS/Linux.
#![cfg(unix)]
#[path = "fixtures/wp_t7/harness.rs"]
mod harness;
use harness::{Group, Sandbox};
use std::fs;
use std::path::{Path, PathBuf};

const FILES: [&str; 6] = [
    "catalog", "unknown", "retired", "machine", "restart", "families",
];
fn dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/wp_t7")
}
fn group(name: &str) -> Group {
    Group::load(&dir().join(format!("{name}.json")))
}

#[test]
fn fixtures_have_no_orphans() {
    let mut wanted: Vec<_> = FILES.iter().map(|s| format!("{s}.json")).collect();
    wanted.push("harness.rs".into());
    wanted.sort();
    let mut actual: Vec<_> = fs::read_dir(dir())
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    actual.sort();
    assert_eq!(actual, wanted);
}

#[test]
fn g1_catalog() {
    let mut g = group("catalog");
    for name in [
        "start",
        "stop",
        "team",
        "agent",
        "send",
        "migrate",
        "schedule",
        "status",
        "models",
        "locate",
        "inbox",
        "restart",
        "add-agent",
        "start-agent",
        "stop-agent",
        "reset-agent",
        "clone-agent",
        "fork-agent",
        "remove-agent",
        "leaders",
        "doctor",
        "approvals",
        "route",
        "leader-role",
        "profile",
        "install-skill",
        "node",
        "claim-leader",
        "kiro",
        "pi",
        "codex",
        "claude",
        "copilot",
        "grok",
        "agy",
    ] {
        g.check(&Sandbox::new(), &[name, "--help"]);
    }
    for argv in [
        &[][..],
        &["-h"],
        &["--help"],
        &["help"],
        &["-V"],
        &["--version"],
    ] {
        g.check(&Sandbox::new(), argv);
    }
    g.finish();
}

#[test]
fn g2_unknown() {
    let mut g = group("unknown");
    for name in [
        "statu",
        "start-agen",
        "sta",
        "zzzzzzzz",
        "",
        "wiat",
        "migrat",
    ] {
        g.check(&Sandbox::new(), &[name]);
    }
    g.finish();
}

#[test]
fn g3_retired() {
    let mut g = group("retired");
    for name in ["quick-start", "coordinator", "attach-leader", "takeover", "shutdown"] {
        for tail in [
            &[][..],
            &["--help"],
            &["--json"],
            &["--workspace", "./missing"],
            &["--json", "--workspace", "./missing"],
        ] {
            let mut argv = vec![name];
            argv.extend_from_slice(tail);
            g.check(&Sandbox::new(), &argv);
        }
        if matches!(name, "quick-start" | "coordinator" | "shutdown") {
            g.check(&Sandbox::new(), &[name, "--team", "--json"]);
            g.check(&Sandbox::new(), &[name, "--", "--json"]);
        }
        if name == "shutdown" {
            // The former compatibility flag is refused with the name, never parsed.
            g.check(&Sandbox::new(), &[name, "--workspace", ".", "--team", "t", "--keep-logs", "--json"]);
        }
    }
    g.finish();
}

#[test]
fn g4_machine_and_literal_tails() {
    let mut g = group("machine");
    for name in ["wait", "attach-app-server-leader"] {
        for tail in [&[][..], &["--json"], &["--help"]] {
            let mut argv = vec![name];
            argv.extend_from_slice(tail);
            g.check(&Sandbox::new(), &argv);
        }
    }
    let route = Sandbox::new();
    for argv in [
        &["route", "set", "pi", "--json", "--", "", "--help", "--json"][..],
        &["route", "add", "pi", "--json", "--", "--", "two words"],
        &["route", "show", "pi", "--json"],
    ] {
        g.check(&route, argv);
    }
    let prompt = Sandbox::new();
    for argv in [
        &["leader-role", "set", "--json", "--", "--help"][..],
        &["leader-role", "append", "--json", "--", "--json"],
        &["leader-role", "show", "--json"],
        &["leader-role", "append", "--", "", "extra"],
    ] {
        g.check(&prompt, argv);
    }
    g.finish();
}

// Both locations have two alive records but no pids, sessions or panes. The cwd
// and nested candidates differ. Seed active_team_key explicitly so a legacy
// state's first-read migration cannot impersonate a command side effect.
fn ambiguous() -> Sandbox {
    let s = Sandbox::new();
    for (name, a, b) in [("", "alpha", "beta"), ("restart", "inner-a", "inner-b")] {
        let base = s.workspace().join(name).join(".team/runtime");
        fs::create_dir_all(&base).unwrap();
        fs::write(base.join("state.json"), serde_json::json!({"active_team_key":null,"teams":{a:{"status":"alive","agents":{}}, b:{"status":"alive","agents":{}}}}).to_string()).unwrap();
    }
    s
}

fn source() -> Sandbox {
    let s = Sandbox::new();
    let src = s.workspace().join("source");
    fs::create_dir_all(src.join("agents")).unwrap();
    fs::write(src.join("TEAM.md"), "---\nname: demo\n---\nFixture team.\n").unwrap();
    fs::write(src.join("agents/worker.md"), "---\nname: worker\nrole: assistant\nprovider: fake\nmodel: fake\nauth_mode: subscription\ndangerously_skip_permissions: false\ntools:\n  - mcp_team\n---\nReply to leader.\n").unwrap();
    s
}

#[test]
fn g5_restart_and_aliases() {
    let mut g = group("restart");
    for argv in [
        &["restart"][..],
        &["restart", "--allow-fresh"],
        &["restart", "./restart"],
        &["restart", "./restart", "--allow-fresh"],
        &["restart", "restart"],
        &["restart", "--dry-run"],
        &["restart", "./restart", "--dry-run"],
        &["restart", "./restart", "--session", "auto", "--dry-run"],
        &[
            "restart",
            "./restart",
            "--session",
            "auto",
            "--team",
            "inner-a",
            "--dry-run",
        ],
        &[
            "restart",
            "--session",
            "fresh",
            "--allow-fresh",
            "--dry-run",
        ],
        &[
            "restart",
            "--session",
            "preserve",
            "--allow-fresh",
            "--dry-run",
        ],
        &["agent", "restart", "restart", "--dry-run"],
        &["team", "restart", "--dry-run"],
        &["team", "restart", "--team", "alpha", "--dry-run"],
        &["team", "stop", "--dry-run"],
    ] {
        g.check(&ambiguous(), argv);
    }
    for name in ["add-agent", "start-agent"] {
        g.check(
            &Sandbox::new(),
            &[name, "worker", "--provider", "pi", "--dry-run"],
        );
    }
    g.finish();
}

#[test]
fn g6_families_and_status() {
    let mut g = group("families");
    for argv in [
        &["start", "--from", "./source", "--dry-run"][..],
        &["team", "start", "--from", "./source", "--dry-run"],
    ] {
        g.check(&source(), argv);
    }
    for argv in [
        &["kiro", "--json"][..],
        &["agent", "add", "worker", "--provider", "pi", "--dry-run"],
        &["agent", "restart"],
        &["leaders", "--json"],
        &["leaders", "--not-an-option"],
        &["route", "status", "--json"],
        &["route", "show", "no-such-provider", "--json"],
        &["claim-leader", "--help"],
        &["claim-leader", "--not-an-option", "--json"],
        &["pi", "--help"],
        &["pi", "--attach-existing", "--", "extra"],
        &["status", "--bogus"],
        &["team", "status", "--bogus"],
        &["status", "--bogus", "--json"],
        &["team", "status", "--bogus", "--json"],
    ] {
        g.check(&Sandbox::new(), argv);
    }
    g.finish();
}
