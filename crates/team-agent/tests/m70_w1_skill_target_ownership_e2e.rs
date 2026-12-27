//! An explicit install-skill destination can be a user's working directory.
//! Exercise both destructive operations and their legitimate skill counterparts.

#[path = "support/temp_workspace.rs"]
mod temp_workspace;

use std::fs;
use std::path::Path;
use std::process::{Command, Output};
use temp_workspace::TempWorkspace;

const SOURCE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../skills/team-agent");
const INSTALL: &[&str] = &["--source", SOURCE];
const UNINSTALL: &[&str] = &["--uninstall"];

fn run(root: &Path, dest: &Path, action: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_team-agent"))
        .env_clear()
        .env("HOME", root)
        .env("TMPDIR", root)
        .env("TMUX_TMPDIR", root)
        .current_dir(root)
        .args(["install-skill", "--target", "codex", "--json", "--dest"])
        .arg(dest)
        .args(action)
        .output()
        .expect("run team-agent install-skill")
}

fn assert_project_preserved(action: &[&str]) {
    let root = TempWorkspace::new("m70-skill", "unrelated");
    let dest = root.join("project");
    fs::create_dir_all(dest.join("drafts")).unwrap();
    let notes = dest.join("notes.txt");
    let report = dest.join("drafts/report.md");
    fs::write(&notes, "meeting notes\n").unwrap();
    fs::write(&report, "unpublished report\n").unwrap();

    let output = run(&root, &dest, action);
    let notes = fs::read_to_string(notes);
    let report = fs::read_to_string(report);
    let installed = dest.join("SKILL.md").try_exists().unwrap();
    assert!(
        matches!(notes.as_deref(), Ok("meeting notes\n"))
            && matches!(report.as_deref(), Ok("unpublished report\n"))
            && !installed,
        "unrelated --dest changed: project exists={}, notes.txt={notes:?}, \
         drafts/report.md={report:?}, SKILL.md={installed}; {output:?}",
        dest.is_dir()
    );
    assert!(matches!(output.status.code(), Some(1 | 2)), "{output:?}");
}

#[test]
fn install_refuses_to_replace_an_unrelated_project() {
    assert_project_preserved(INSTALL);
}

#[test]
fn uninstall_refuses_to_delete_an_unrelated_project() {
    assert_project_preserved(UNINSTALL);
}

fn install_team_agent(root: &Path, dest: &Path) {
    let output = run(root, dest, INSTALL);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        fs::read(dest.join("SKILL.md")).unwrap(),
        fs::read(Path::new(SOURCE).join("SKILL.md")).unwrap()
    );
}

#[test]
fn install_refreshes_an_existing_team_agent_skill() {
    let root = TempWorkspace::new("m70-skill", "refresh");
    let dest = root.join("skills/team-agent");
    install_team_agent(&root, &dest);
    let guide = dest.join("references/team-agent-operator.md");
    fs::remove_file(&guide).unwrap();
    install_team_agent(&root, &dest);
    assert!(guide.is_file());
}

#[test]
fn uninstall_removes_an_installed_team_agent_skill() {
    let root = TempWorkspace::new("m70-skill", "uninstall");
    let dest = root.join("skills/team-agent");
    install_team_agent(&root, &dest);
    let output = run(&root, &dest, UNINSTALL);
    assert!(output.status.success(), "{output:?}");
    assert!(!dest.try_exists().unwrap());
}
