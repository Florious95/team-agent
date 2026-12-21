//! M39 · backend:leader/structured-leader-host and backend:leader/pi-rpc-leader (host selection).
//!
//! `team-agent pi --mode rpc` and `team-agent codex --mode app-server` select a structured
//! leader before the delimiter; `--host process|tmux` picks the keeper (default `process`
//! outside tmux). Admission happens before the native lookup, and a launch that fails
//! leaves no bound leader behind. No provider or tmux binary exists on PATH here, so a
//! correct launcher must get as far as "native program not found" and no further.
#![cfg(unix)]
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]
#[path = "support/temp_workspace.rs"]
mod temp_workspace;

use serde_json::Value;
use std::{fs, process::Command};
use temp_workspace::TempWorkspace;

struct Run {
    ok: bool,
    text: String,
    state: Option<Value>,
    registry: usize,
}

fn launch(provider: &str, args: &[&str]) -> Run {
    let home = TempWorkspace::new("m39", "host");
    let work = home.join("work");
    let empty = home.join("empty-bin");
    fs::create_dir_all(&work).unwrap();
    fs::create_dir_all(&empty).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_team-agent"))
        .env_clear()
        .env("PATH", &empty)
        .env("HOME", home.path())
        .env("TMPDIR", home.path())
        .env("TEAM_AGENT_TEST_TMP", home.path())
        .current_dir(&work)
        .arg(provider)
        .args(args)
        .output()
        .unwrap();
    let registry = home.join(".team-agent/leaders");
    Run {
        ok: out.status.success(),
        text: format!(
            "{}{}",
            String::from_utf8_lossy(&out.stderr),
            String::from_utf8_lossy(&out.stdout)
        ),
        state: fs::read(work.join(".team/runtime/state.json"))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok()),
        registry: fs::read_dir(&registry)
            .map(|d| {
                d.filter(|e| {
                    e.as_ref()
                        .unwrap()
                        .path()
                        .extension()
                        .is_some_and(|x| x == "json")
                })
                .count()
            })
            .unwrap_or(0),
    }
}

fn is_usage_error(text: &str) -> bool {
    let lower = text.to_lowercase();
    lower.contains("usage error")
        || lower.contains("unknown option")
        || lower.contains("unexpected argument")
        || lower.contains("unrecognized")
}

fn assert_reached_native_lookup(provider: &str, args: &[&str]) {
    let run = launch(provider, args);
    assert!(!run.ok, "{provider} {args:?}: no native program exists");
    assert!(
        !is_usage_error(&run.text),
        "{provider} {args:?} is a valid launcher selection: {}",
        run.text
    );
    let lower = run.text.to_lowercase();
    assert!(
        lower.contains(provider)
            && (lower.contains("not found")
                || lower.contains("not installed")
                || lower.contains("no such file")),
        "{provider} {args:?} should fail at the native lookup: {}",
        run.text
    );
    if let Some(state) = &run.state {
        for (key, team) in state["teams"].as_object().into_iter().flatten() {
            assert_ne!(
                team["leader_receiver"]["status"], "attached",
                "{provider} {args:?}: a failed launch rolls back its reservation ({key}): {state}"
            );
        }
    }
    assert_eq!(
        run.registry, 0,
        "{provider} {args:?}: no leader registration after a failed start"
    );
}

/// A recording `codex` that never becomes ready, and a `tmux` that records any use. Each call
/// is logged as `<tool> <subcommand>`: global `-c/--config/--enable/--disable K` pairs that
/// precede the subcommand are skipped (Codex accepts them there), and any exact `--mode` or
/// `--host` argument anywhere is logged as `LAUNCHER <flag>`.
const RECORDER: &str = r#"#!/bin/sh
sub=; bad=
while [ $# -gt 0 ]; do
  case "$1" in
    -c|--config|--enable|--disable) if [ -z "$sub" ]; then shift; [ $# -gt 0 ] && shift; continue; fi ;;
    --mode|--host) bad="$bad $1" ;;
  esac
  [ -z "$sub" ] && sub=$1
  shift
done
printf '%s %s%s\n' "$(basename "$0")" "$sub" "${bad:+ LAUNCHER$bad}" >> "$M39_ARGV"
exit 3
"#;

#[test]
fn codex_app_server_mode_runs_the_native_server_and_a_process_host_needs_no_tmux() {
    for (args, tmux_allowed) in [
        (vec!["--mode", "app-server"], false),
        (vec!["--mode", "app-server", "--host", "process"], false),
        (vec!["--mode", "app-server", "--host", "tmux"], true),
    ] {
        let home = TempWorkspace::new("m39", "codexhost");
        let (work, bin, log) = (home.join("work"), home.join("bin"), home.join("argv.log"));
        fs::create_dir_all(&work).unwrap();
        fs::create_dir_all(&bin).unwrap();
        for tool in ["codex", "tmux"] {
            fs::write(bin.join(tool), RECORDER).unwrap();
            fs::set_permissions(
                bin.join(tool),
                std::os::unix::fs::PermissionsExt::from_mode(0o755),
            )
            .unwrap();
        }
        let out = Command::new(env!("CARGO_BIN_EXE_team-agent"))
            .env_clear()
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .env("HOME", home.path())
            .env("TMPDIR", home.path())
            .env("TEAM_AGENT_TEST_TMP", home.path())
            .env("M39_ARGV", &log)
            .current_dir(&work)
            .arg("codex")
            .args(&args)
            .output()
            .unwrap();
        let calls = fs::read_to_string(&log).unwrap_or_default();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stderr),
            String::from_utf8_lossy(&out.stdout)
        );
        assert!(
            !out.status.success(),
            "{args:?}: the recorder never becomes ready: {text}"
        );
        // `--host tmux` keeps the server in a pane, so a refusing tmux stops it before Codex.
        assert!(
            if tmux_allowed {
                calls.lines().any(|l| l.starts_with("tmux"))
            } else {
                calls.lines().any(|l| l == "codex app-server")
            },
            "{args:?}: the native child is `codex app-server`; calls={calls:?} out={text}"
        );
        assert!(
            !calls
                .lines()
                .any(|l| l.starts_with("codex") && l.contains("LAUNCHER")),
            "{args:?}: launcher flags never reach Codex; calls={calls:?}"
        );
        if !tmux_allowed {
            assert!(
                !calls.lines().any(|l| l.starts_with("tmux")),
                "{args:?}: a process host uses no tmux; calls={calls:?}"
            );
        }
    }
}

#[test]
fn pi_rpc_mode_before_the_delimiter_selects_a_host() {
    for args in [
        vec!["--mode", "rpc"],
        vec!["--mode", "rpc", "--host", "process"],
        vec!["--mode", "rpc", "--host", "tmux"],
    ] {
        assert_reached_native_lookup("pi", &args);
    }
}

#[test]
fn host_and_mode_spellings_are_strict_and_refused_before_any_effect() {
    for (provider, args) in [
        ("codex", vec!["--mode", "app-server", "--host", "screen"]),
        ("codex", vec!["--mode", "app-server", "--host"]),
        ("codex", vec!["--mode=app-server"]),
        ("codex", vec!["--mode", "app_server"]),
        ("codex", vec!["--mode", "rpc"]),
        (
            "codex",
            vec!["--mode", "app-server", "--mode", "app-server"],
        ),
        ("pi", vec!["--mode", "app-server"]),
        ("pi", vec!["--mode", "rpc", "--host", "screen"]),
        ("pi", vec!["--mode", "rpc", "--", "--mode", "rpc"]),
    ] {
        let run = launch(provider, &args);
        assert!(!run.ok, "{provider} {args:?}: {}", run.text);
        assert!(
            !run.text.to_lowercase().contains("not found"),
            "{provider} {args:?} must be refused by the launcher, not by the native lookup: {}",
            run.text
        );
        assert!(
            run.state.is_none(),
            "{provider} {args:?}: refused before reserving a team"
        );
    }
}

#[test]
fn a_structured_pi_leader_never_reuses_a_caller_terminal() {
    for flag in [
        vec!["--external-leader"],
        vec!["--attach"],
        vec!["--attach-existing"],
        vec!["--attach-session", "other"],
        vec!["--allow-nested-attach"],
        vec!["--confirm"],
        vec!["--json"],
    ] {
        let mut args = vec!["--mode", "rpc", "--host", "process"];
        args.extend(flag.iter().copied());
        let run = launch("pi", &args);
        assert!(
            !run.ok && !run.text.to_lowercase().contains("not found"),
            "{args:?}: {}",
            run.text
        );
        assert!(
            run.state.is_none(),
            "{args:?}: refused before reserving a team"
        );
    }
}

#[test]
fn ordinary_terminal_leaders_keep_their_meaning() {
    // Control: the plain launcher still reaches the native lookup unchanged.
    for provider in ["codex", "pi"] {
        let run = launch(provider, &[]);
        assert!(!run.ok, "{provider}: {}", run.text);
        assert!(!is_usage_error(&run.text), "{provider}: {}", run.text);
    }
}
