//! P0-H2-8 (row CL6).
//!
//! Contract: L2 cli:install/install-skill-copies-the-skill-into-each-provider-home-or-previews-the-plan
//! (State / Branches): `--dry-run`'s `removed_stale` is the number of files the
//! real run would remove from the existing destination, so a preview over a
//! destination holding files reports them; `--uninstall` removes the destination
//! of each chosen target, which is `--dest` when given.
//!
//! Hermetic: every CLI child starts from a cleared environment with an isolated
//! HOME (so the default provider-home destination is a scratch directory too),
//! its own TMPDIR and cwd.
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

fn case_root(tag: &str) -> PathBuf {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let base = std::env::var_os("TEAM_AGENT_TEST_TMP")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let root = base.join(format!(
        "ta-h2-8-{tag}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&root).unwrap();
    root.canonicalize().unwrap()
}

fn skill_source() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../skills/team-agent")
}

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), &target).unwrap();
        }
    }
}

fn install_skill(root: &Path, args: &[&str]) -> Value {
    let output = Command::new(env!("CARGO_BIN_EXE_team-agent"))
        .arg("install-skill")
        .args(args)
        .arg("--json")
        .env_clear()
        .env("HOME", root.join("home"))
        .env("TMPDIR", root.join("tmp"))
        .env("PATH", "/usr/bin:/bin")
        .current_dir(root.join("cwd"))
        .output()
        .expect("run team-agent install-skill");
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    serde_json::from_str(stdout.trim()).unwrap_or_else(|error| {
        panic!(
            "install-skill must answer JSON: {error}; args={args:?} stdout={stdout} stderr={}",
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

fn setup(tag: &str) -> PathBuf {
    let root = case_root(tag);
    for dir in ["home", "tmp", "cwd"] {
        std::fs::create_dir_all(root.join(dir)).unwrap();
    }
    root
}

#[test]
fn install_skill_preview_reports_the_same_removed_stale_count_as_the_real_run() {
    let root = setup("preview");
    let source = skill_source();
    let dest = root.join("scratch-dest/team-agent");
    copy_tree(&source, &dest);
    std::fs::write(dest.join("EXTRA-USER-FILE.txt"), "user notes\n").unwrap();
    let (source_s, dest_s) = (source.display().to_string(), dest.display().to_string());
    let args = ["--source", source_s.as_str(), "--target", "claude", "--dest", dest_s.as_str()];

    let preview = install_skill(&root, &[&args[..], &["--dry-run"]].concat());
    assert!(dest.join("EXTRA-USER-FILE.txt").exists(), "precondition: the preview must write nothing");
    let real = install_skill(&root, &args);
    assert!(
        !dest.join("EXTRA-USER-FILE.txt").exists(),
        "precondition: the real run replaces the destination (the extra file is removed); real={real}"
    );
    let preview_count = &preview["installed"][0]["removed_stale"];
    let real_count = &real["installed"][0]["removed_stale"];
    assert!(
        real_count.as_u64().is_some_and(|n| n > 0) && preview_count == real_count,
        "CL6: --dry-run's removed_stale must equal the number of files the real run removes from \
         the existing destination; preview removed_stale={preview_count} real removed_stale={real_count}\n\
         preview={preview}\nreal={real}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn install_skill_uninstall_acts_on_dest_and_leaves_the_default_home_destination_alone() {
    let root = setup("uninstall");
    let default_dest = root.join("home/.claude/skills/team-agent");
    std::fs::create_dir_all(&default_dest).unwrap();
    std::fs::write(default_dest.join("marker"), "default home skill\n").unwrap();
    let dest = root.join("scratch-dest/team-agent");
    std::fs::create_dir_all(&dest).unwrap();
    std::fs::write(dest.join("SKILL.md"), "---\nname: team-agent\n---\nscratch\n").unwrap();
    let dest_s = dest.display().to_string();

    let preview = install_skill(&root, &["--uninstall", "--target", "claude", "--dest", dest_s.as_str(), "--dry-run"]);
    let previewed = preview["uninstalled"][0]["dest"].as_str().map(PathBuf::from);
    assert_eq!(
        previewed.as_deref().map(|p| p.canonicalize().unwrap_or_else(|_| p.to_path_buf())),
        Some(dest.clone()),
        "CL6: --uninstall must act on --dest when given (preview must name it); preview={preview}"
    );
    let real = install_skill(&root, &["--uninstall", "--target", "claude", "--dest", dest_s.as_str()]);
    assert!(
        !dest.exists() && default_dest.join("marker").exists(),
        "CL6: --uninstall --dest must remove only the --dest directory and leave the default \
         home destination alone; dest exists={} default marker exists={} real={real}",
        dest.exists(),
        default_dest.join("marker").exists()
    );
    let _ = std::fs::remove_dir_all(&root);
}
