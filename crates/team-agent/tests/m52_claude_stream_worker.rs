//! M52 PR0 · interim refusal of the `claude_stream` worker while its leaf is a stub
//! (backend:providers/a-role-documents-provider-name-routes-its-teammate-to-a-contract-leaf-or-the-legacy-runtime).
//!
//! The name is known, its launch ability is not verified yet: `start` refuses, names the id and
//! creates no pane, provider process or seat file. The track that delivers the real leaf replaces
//! this file with the full contract.
#![cfg(unix)]
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]
#[path = "e2e/framework.rs"]
pub mod framework;
use framework::{run_ta_env, state_has_agent, TaResult, TestWorkspace};
use std::{fs, os::unix::fs::PermissionsExt, path::{Path, PathBuf}};

const ID: &str = "claude_stream";
const CLI: &str = "claude";
const SEAT: &str = "m52-seat";

fn executable(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// Run with a scripted provider CLI and a tmux that records its commands before the real one.
fn run(ws: &TestWorkspace, args: &[&str]) -> (TaResult, String, String) {
    let bin = ws.path().join("bin");
    fs::create_dir_all(&bin).unwrap();
    let path = std::env::var_os("PATH").unwrap_or_default();
    let tmux = std::env::split_paths(&path).map(|d| d.join("tmux")).find(|p| p.is_file()).expect("tmux on PATH");
    let log = |name: &str| bin.join(format!("{name}.log"));
    let record = |name: &str| format!("#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n", log(name).display());
    executable(&bin.join(CLI), &format!("{}exit 1\n", record(CLI)));
    executable(&bin.join("tmux"), &format!("{}exec '{}' \"$@\"\n", record("tmux"), tmux.display()));
    let path = std::env::join_paths(std::iter::once(bin.clone()).chain(std::env::split_paths(&path))).unwrap();
    let out = run_ta_env(ws, args, &[("PATH", path.to_str().unwrap())]);
    let read = |name: &str| fs::read_to_string(log(name)).unwrap_or_default();
    (out, read("tmux"), read(CLI))
}

fn seat_files(at: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(at) else { return Vec::new() };
    entries.flat_map(|entry| {
        let path = entry.unwrap().path();
        let mut found = if path.is_dir() { seat_files(&path) } else { Vec::new() };
        if path.file_name().unwrap().to_string_lossy().contains(SEAT) {
            found.push(path);
        }
        found
    }).collect()
}

#[track_caller]
fn assert_refused(ws: &TestWorkspace, (out, tmux, cli): (TaResult, String, String)) {
    let text = format!("{}{}", out.stdout, out.stderr);
    assert!(!out.is_success(), "{text}");
    assert!(text.contains("contract runtime capability is not available"), "{text}");
    assert!(text.contains(ID), "the refusal names {ID}: {text}");
    for verb in ["new-session", "new-window", "split-window", "respawn"] {
        assert!(!tmux.contains(verb), "a pane was created before the refusal: {tmux}");
    }
    assert_eq!(cli, "", "{CLI} must not run");
    assert_eq!(seat_files(&ws.path().join(".team")), Vec::<PathBuf>::new(), "seat files were written");
    if ws.state_json_path().exists() {
        assert!(!state_has_agent(&ws.read_state(), SEAT), "{}", ws.read_state());
    }
}

#[test]
fn a_named_start_is_refused_before_any_effect() {
    let ws = TestWorkspace::new("m52-named").with_owned_caller();
    let run = run(&ws, &["start", SEAT, "--provider", ID, "--model", "m1", "--bypass", "false", "--json"]);
    assert_refused(&ws, run);
}

#[test]
fn a_roster_start_is_refused_before_any_effect() {
    let ws = TestWorkspace::new("m52-roster").with_owned_caller();
    let agents = ws.path().join("roles/agents");
    fs::create_dir_all(&agents).unwrap();
    fs::write(ws.path().join("roles/TEAM.md"), "---\nname: demo\nobjective: bounded\n---\nTeam.\n").unwrap();
    fs::write(agents.join(format!("{SEAT}.md")), format!(
        "---\nname: {SEAT}\nrole: worker\nprovider: {ID}\nmodel: m1\nauth_mode: subscription\ndangerously_skip_permissions: false\n---\nDuties.\n",
    )).unwrap();
    let run = run(&ws, &["start", "--from", "roles", "--json"]);
    assert_refused(&ws, run);
}
