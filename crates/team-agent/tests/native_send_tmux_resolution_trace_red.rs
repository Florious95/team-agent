//! Trace one real native-seat send through the shipped CLI. Codex physical input is admitted on
//! macOS only. On Linux the same seat must fail closed, without input or a PATH suffix lookup.
#![cfg(any(target_os = "macos", target_os = "linux"))]
#[path = "support/contract_tui.rs"]
mod contract_tui;
use contract_tui::{Composer, History, Lab, SEAT, TEAM};
use serde_json::Value;
use std::{env, fs, path::Path, process::Command};

#[test]
#[ignore = "pane process for the contract seat lab"]
fn fake_codex_tui() { contract_tui::fake_codex_tui_main(); }

#[test]
fn native_send_resolves_tmux_at_most_once_and_never_probes_past_first_match() {
    let lab = Lab::served("path", Composer::Ready, History::Worked);
    let prefix = lab.root.join("prefix");
    let suffix = lab.root.join("suffix");
    fs::create_dir(&suffix).unwrap();
    let witness = suffix.join("executed");
    contract_tui::write_executable(&suffix.join("tmux"), &format!("#!/bin/sh\n: > '{}'\nexit 1\n", witness.display()));
    let first = lab.server.tmux.parent().unwrap();
    let path = env::join_paths([prefix.as_path(), first, suffix.as_path()].into_iter().map(Path::to_owned)
        .chain(env::split_paths(&env::var_os("PATH").unwrap()))).unwrap();
    let cli = env!("CARGO_BIN_EXE_team-agent");
    let mut cmd;
    #[cfg(target_os = "macos")]
    {
        let observer = lab.root.join("observer.dylib");
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tmux_path_observer.c");
        assert!(Command::new("cc").args(["-dynamiclib", "-o"]).arg(&observer).arg(source).status().unwrap().success());
        cmd = Command::new(cli);
        cmd.env_clear().env("DYLD_INSERT_LIBRARIES", observer).env("TRACE_TMUX_PREFIX", prefix.join("tmux"))
            .env("TRACE_TMUX_FIRST", first.join("tmux")).env("TRACE_TMUX_SUFFIX", suffix.join("tmux"));
    }
    #[cfg(target_os = "linux")]
    {
        cmd = Command::new("strace");
        cmd.env_clear().args(["-f", "-qq", "-s", "4096", "-e", "trace=%file,execve", "-o"])
            .arg(lab.root.join("send.strace")).arg(cli);
    }
    let output = cmd.current_dir(&lab.root).env("HOME", lab.root.join("home")).env("TMPDIR", "/tmp").env("PATH", path)
        .args(["send", "--detail", SEAT, "resolution trace probe", "--team", TEAM, "--workspace"])
        .arg(&lab.root).arg("--json").output().unwrap();
    let receipt: Value = serde_json::from_slice(&output.stdout).expect("real CLI JSON receipt");
    assert!(!witness.exists(), "executed tmux beyond the first valid PATH entry");
    #[cfg(target_os = "macos")]
    {
        assert_eq!(receipt["delivery"], "physical", "{receipt}");
        assert!(lab.inputs().contains("resolution trace probe"), "receipt without physical input");
        let trace = String::from_utf8_lossy(&output.stderr);
        let count = |label: &str| trace.lines().filter(|row| *row == label).count();
        let (prefix, hit, past) = (count("tmux:0"), count("tmux:1"), count("tmux:2"));
        eprintln!("tmux metadata probes: prefix={prefix}, first={hit}, suffix={past}");
        assert!(prefix > 0 && hit > 0, "missing positive controls: {trace}");
        assert_eq!(past, 0, "metadata probe beyond the first valid tmux");
        assert_eq!(prefix, 1, "more than one tmux resolution for one physical send");
    }
    #[cfg(target_os = "linux")]
    {
        assert!(receipt.to_string().contains("ProfileUnavailable") && receipt["delivery"] != "physical", "{receipt}");
        assert!(lab.inputs().is_empty(), "unsupported Linux profile received terminal input");
        let trace = fs::read_to_string(lab.root.join("send.strace")).unwrap();
        let touched = |dir: &Path| trace.contains(&format!("\"{}\"", dir.join("tmux").display()));
        assert!(touched(&prefix) && touched(first), "missing positive controls");
        assert!(!touched(&suffix), "probed tmux beyond the first valid PATH match");
    }
}
