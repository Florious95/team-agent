//! M70 Wave 1, RC-0002.
//!
//! Contract: L2 cli:install/install-skill-copies-the-skill-into-each-provider-home-or-previews-the-plan
//! (ownership check): with `--dest`, install and `--uninstall` act only on a path that
//! does not exist, a directory without entries, or a directory whose readable
//! `SKILL.md` front matter `name` is exactly `team-agent`. Anything else is refused
//! before any write, with and without `--dry-run`. A symlink is judged by the
//! directory it points to, and only the link is replaced or removed. The three
//! default provider directories are not checked.
//!
//! Every CLI child starts from a cleared environment with its own HOME, TMPDIR
//! and cwd. Everything a command could touch next to `--dest` is compared byte for
//! byte, so a leftover staging directory counts as a write.
#![cfg(unix)]

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{json, Value};

const REFUSAL: &str = "not a team-agent skill directory";
const OWNED: &str = "---\nname: team-agent\ndescription: an older release\n---\n# Older release\n";
const OPERATIONS: [Operation; 4] = [
    Operation::new("install", false, false),
    Operation::new("install --dry-run", false, true),
    Operation::new("uninstall", true, false),
    Operation::new("uninstall --dry-run", true, true),
];

#[derive(Clone, Copy)]
struct Operation {
    label: &'static str,
    uninstall: bool,
    dry_run: bool,
}

impl Operation {
    const fn new(label: &'static str, uninstall: bool, dry_run: bool) -> Self {
        Self {
            label,
            uninstall,
            dry_run,
        }
    }
}

struct Answer {
    code: Option<i32>,
    text: String,
    json: Value,
}

struct Case {
    root: PathBuf,
}

impl Case {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "ta-m70-w1-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        for dir in ["home", "tmp", "cwd", "place"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        let root = root.canonicalize().unwrap();
        put(
            &root.join("source/SKILL.md"),
            "---\nname: team-agent\n---\n# Fresh release\n",
        );
        put(&root.join("source/references/guide.md"), "fresh guide\n");
        Self { root }
    }

    /// The only area the tests hand to `--dest`.
    fn place(&self) -> PathBuf {
        self.root.join("place")
    }

    /// Named like the skill on purpose: the name alone proves nothing.
    fn dest(&self) -> PathBuf {
        self.place().join("team-agent")
    }

    fn source(&self) -> PathBuf {
        self.root.join("source")
    }

    fn run(&self, operation: Operation, target: &str, dest: Option<&Path>, json: bool) -> Answer {
        let mut command = Command::new(env!("CARGO_BIN_EXE_team-agent"));
        command.args(["install-skill", "--target", target]);
        if operation.uninstall {
            command.arg("--uninstall");
        } else {
            command.arg("--source").arg(self.source());
        }
        if let Some(dest) = dest {
            command.arg("--dest").arg(dest);
        }
        if operation.dry_run {
            command.arg("--dry-run");
        }
        if json {
            command.arg("--json");
        }
        let output = command
            .env_clear()
            .env("HOME", self.root.join("home"))
            .env("TMPDIR", self.root.join("tmp"))
            .env("PATH", "/usr/bin:/bin")
            .current_dir(self.root.join("cwd"))
            .output()
            .expect("run team-agent install-skill");
        let stdout = String::from_utf8_lossy(&output.stdout);
        Answer {
            code: output.status.code(),
            json: serde_json::from_str(stdout.trim()).unwrap_or(Value::Null),
            text: format!("{stdout}{}", String::from_utf8_lossy(&output.stderr)),
        }
    }
}

impl Drop for Case {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn put(path: &Path, content: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

/// Relative path to kind and content, for everything below `root`; links are not followed.
fn tree(root: &Path) -> BTreeMap<PathBuf, String> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, String>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let meta = fs::symlink_metadata(&path).unwrap();
            let state = if meta.is_symlink() {
                format!("link to {}", fs::read_link(&path).unwrap().display())
            } else if meta.is_dir() {
                walk(root, &path, out);
                "directory".to_string()
            } else {
                format!("file {:?}", bytes(&path, &meta))
            };
            out.insert(path.strip_prefix(root).unwrap().to_path_buf(), state);
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

/// Reads a file even when its mode denies it, leaving the mode as found.
fn bytes(path: &Path, meta: &fs::Metadata) -> Vec<u8> {
    fs::read(path).unwrap_or_else(|_| {
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
        let content = fs::read(path).unwrap();
        fs::set_permissions(path, meta.permissions()).unwrap();
        content
    })
}

/// Runs all four operations, each on its own copy of the fixture, and lists
/// every one that does not refuse or does not leave the surroundings untouched.
fn check_refused(what: &str, prepare: impl Fn(&Case)) -> Vec<String> {
    let mut failures = Vec::new();
    for operation in OPERATIONS {
        let case = Case::new();
        prepare(&case);
        let before = tree(&case.place());
        let answer = case.run(operation, "claude", Some(&case.dest()), true);
        let after = tree(&case.place());

        let mut wrong = Vec::new();
        if answer.code != Some(1) {
            wrong.push(format!("exit {:?} instead of 1", answer.code));
        }
        if !answer.text.contains(REFUSAL) {
            wrong.push(format!("answer lacks {REFUSAL:?}"));
        }
        if !answer.text.contains(case.dest().to_str().unwrap()) {
            wrong.push("answer lacks the --dest path".to_string());
        }
        for receipt in ["installed", "uninstalled"] {
            if answer.json.get(receipt).is_some() {
                wrong.push(format!("answer carries an {receipt:?} receipt"));
            }
        }
        for (path, state) in &before {
            if after.get(path) != Some(state) {
                wrong.push(format!("lost or changed {}", path.display()));
            }
        }
        for path in after.keys().filter(|path| !before.contains_key(*path)) {
            wrong.push(format!("wrote {}", path.display()));
        }
        if !wrong.is_empty() {
            failures.push(format!(
                "{what}: {}: {}\n    answer: {}",
                operation.label,
                wrong.join("; "),
                answer.text.trim()
            ));
        }
    }
    failures
}

fn assert_all_refused(failures: Vec<String>) {
    assert!(
        failures.is_empty(),
        "RC-0002: --dest must be refused with nothing touched, but {} operations differ:\n  {}",
        failures.len(),
        failures.join("\n  ")
    );
}

/// Runs all four operations, each on its own copy of the fixture, and requires
/// the documented receipt and effect. `files` is the number of files the
/// destination holds; `None` leaves `removed_stale` unchecked.
fn assert_accepted(what: &str, files: Option<usize>, prepare: impl Fn(&Case)) {
    for operation in OPERATIONS {
        let case = Case::new();
        prepare(&case);
        let dest = case.dest();
        let existed = dest.exists();
        let before = tree(&case.place());
        let answer = case.run(operation, "claude", Some(&dest), true);
        let context = format!("{what}: {}: {}", operation.label, answer.text);

        assert_eq!(answer.code, Some(0), "{context}");
        assert_eq!(answer.json["ok"], true, "{context}");
        let list = if operation.uninstall {
            "uninstalled"
        } else {
            "installed"
        };
        let receipt = &answer.json[list][0];
        assert_eq!(receipt["target"], "claude", "{context}");
        assert_eq!(receipt["dest"], json!(dest), "{context}");
        assert_eq!(receipt["dry_run"], operation.dry_run, "{context}");
        if operation.uninstall {
            assert_eq!(receipt["removed"], existed, "{context}");
        } else if let Some(files) = files {
            assert_eq!(receipt["removed_stale"], files, "{context}");
        }

        let mut after = tree(&case.place());
        if operation.dry_run {
            assert_eq!(after, before, "a preview writes nothing; {context}");
            continue;
        }
        if operation.uninstall {
            assert!(
                fs::symlink_metadata(&dest).is_err(),
                "the destination is gone; {context}"
            );
        } else {
            assert!(
                fs::symlink_metadata(&dest).unwrap().is_dir(),
                "the destination is a directory of its own; {context}"
            );
            assert_eq!(tree(&dest), tree(&case.source()), "{context}");
        }
        // Whatever lies beside the destination, link targets included, stays as it was.
        let mut beside = before;
        beside.retain(|path, _| !path.starts_with("team-agent"));
        after.retain(|path, _| !path.starts_with("team-agent"));
        assert_eq!(after, beside, "{context}");
    }
}

fn unrelated(dir: &Path) {
    put(&dir.join("notes.txt"), "my notes\n");
    put(&dir.join("photos/2026/trip.txt"), "my trip\n");
    fs::create_dir_all(dir.join("drafts")).unwrap();
}

#[test]
fn a_destination_that_does_not_exist_is_accepted() {
    assert_accepted("a path that does not exist", Some(0), |_| {});
}

#[test]
fn an_empty_directory_is_accepted() {
    assert_accepted("an empty directory", Some(0), |case| {
        fs::create_dir(case.dest()).unwrap();
    });
}

#[test]
fn a_directory_marked_as_the_skill_is_accepted_with_extra_and_missing_files() {
    assert_accepted("a marked directory", Some(2), |case| {
        put(&case.dest().join("SKILL.md"), OWNED);
        put(&case.dest().join("mine/extra.txt"), "an extra file\n");
    });
}

#[test]
fn a_directory_holding_the_shipped_skill_file_is_accepted() {
    let shipped = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../skills/team-agent/SKILL.md");
    let shipped = fs::read_to_string(shipped).unwrap();
    assert_accepted("the shipped SKILL.md", Some(1), |case| {
        put(&case.dest().join("SKILL.md"), &shipped);
    });
}

#[test]
fn a_link_to_a_marked_or_empty_directory_loses_only_the_link() {
    assert_accepted("a link to a marked directory", None, |case| {
        let real = case.place().join("real");
        put(&real.join("SKILL.md"), OWNED);
        put(&real.join("mine/extra.txt"), "an extra file\n");
        symlink(&real, case.dest()).unwrap();
    });
    assert_accepted("a link to an empty directory", None, |case| {
        let real = case.place().join("real");
        fs::create_dir(&real).unwrap();
        symlink(&real, case.dest()).unwrap();
    });
}

#[test]
fn a_destination_that_is_not_a_directory_is_refused() {
    assert_all_refused(check_refused("a regular file", |case| {
        put(&case.dest(), OWNED);
    }));
}

#[test]
fn an_unrelated_directory_is_refused_and_keeps_every_file() {
    assert_all_refused(check_refused("an unrelated directory", |case| {
        unrelated(&case.dest());
    }));
}

#[test]
fn a_refusal_without_json_names_the_path_and_the_reason() {
    for operation in OPERATIONS {
        let case = Case::new();
        unrelated(&case.dest());
        let before = tree(&case.place());
        let answer = case.run(operation, "claude", Some(&case.dest()), false);
        let context = format!("RC-0002: {}: {}", operation.label, answer.text);
        assert_eq!(answer.code, Some(1), "{context}");
        assert!(answer.text.contains(REFUSAL), "{context}");
        assert!(
            answer.text.contains(case.dest().to_str().unwrap()),
            "{context}"
        );
        assert_eq!(tree(&case.place()), before, "{context}");
    }
}

#[test]
fn a_partial_copy_without_the_skill_file_is_refused() {
    assert_all_refused(check_refused("a partial copy without SKILL.md", |case| {
        put(&case.dest().join("references/guide.md"), "older guide\n");
        put(&case.dest().join("command-coverage.json"), "{}\n");
    }));
}

#[test]
fn a_directory_with_only_empty_subdirectories_or_a_hidden_file_is_refused() {
    let mut failures = Vec::new();
    failures.extend(check_refused(
        "a directory of empty subdirectories",
        |case| {
            fs::create_dir_all(case.dest().join("references/nested")).unwrap();
            fs::create_dir_all(case.dest().join("docs")).unwrap();
        },
    ));
    failures.extend(check_refused(
        "a directory with only a hidden file",
        |case| {
            put(&case.dest().join(".keep"), "");
        },
    ));
    assert_all_refused(failures);
}

#[test]
fn a_skill_file_with_another_name_is_refused() {
    let mut failures = Vec::new();
    for name in [
        "other-skill",
        "team-agent-notes",
        "my-team-agent",
        "Team-Agent",
        "",
    ] {
        failures.extend(check_refused(&format!("a skill named {name:?}"), |case| {
            let body = format!("---\nname: {name}\ndescription: team-agent\n---\n# team-agent\n");
            put(&case.dest().join("SKILL.md"), &body);
            put(&case.dest().join("references/mine.md"), "my reference\n");
        }));
    }
    assert_all_refused(failures);
}

#[test]
fn a_skill_file_without_a_front_matter_name_is_refused() {
    let mut failures = Vec::new();
    for (what, body) in [
        ("an empty SKILL.md", ""),
        (
            "a SKILL.md without front matter",
            "# team-agent\n\nname: team-agent\n",
        ),
        (
            "front matter without a name",
            "---\ndescription: team-agent\n---\n# team-agent\n",
        ),
        (
            "a name only below the front matter",
            "---\ndescription: mine\n---\nname: team-agent\n",
        ),
        (
            "a name only inside another front matter key",
            "---\nmetadata:\n  name: team-agent\n---\n# Mine\n",
        ),
    ] {
        failures.extend(check_refused(what, |case| {
            put(&case.dest().join("SKILL.md"), body);
            put(&case.dest().join("mine.txt"), "my file\n");
        }));
    }
    assert_all_refused(failures);
}

#[test]
fn an_unreadable_skill_file_is_refused() {
    let mut failures = Vec::new();
    failures.extend(check_refused("a SKILL.md that is a directory", |case| {
        put(&case.dest().join("SKILL.md/mine.txt"), "my file\n");
    }));
    failures.extend(check_refused(
        "a SKILL.md whose mode denies reading",
        |case| {
            let skill = case.dest().join("SKILL.md");
            put(&skill, OWNED);
            fs::set_permissions(&skill, fs::Permissions::from_mode(0o000)).unwrap();
            assert!(
                fs::read(&skill).is_err(),
                "precondition: run as a user the file mode applies to"
            );
        },
    ));
    assert_all_refused(failures);
}

#[test]
fn a_link_to_anything_unproven_is_refused_and_keeps_link_and_target() {
    let mut failures = Vec::new();
    failures.extend(check_refused("a link to an unrelated directory", |case| {
        let real = case.place().join("real");
        unrelated(&real);
        symlink(&real, case.dest()).unwrap();
    }));
    failures.extend(check_refused("a link to a regular file", |case| {
        let real = case.place().join("real.md");
        put(&real, OWNED);
        symlink(&real, case.dest()).unwrap();
    }));
    assert_all_refused(failures);
}

#[test]
fn the_default_provider_directories_are_replaced_and_removed_without_a_check() {
    let providers = ["codex", "claude", "copilot"];
    for target in ["codex", "claude", "copilot", "all"] {
        for operation in OPERATIONS {
            let case = Case::new();
            let home = |provider: &str| {
                case.root
                    .join(format!("home/.{provider}/skills/team-agent"))
            };
            for provider in providers {
                unrelated(&home(provider));
            }
            let untouched = tree(&home("claude"));
            let answer = case.run(operation, target, None, true);
            let context = format!("--target {target}: {}: {}", operation.label, answer.text);
            assert_eq!(answer.code, Some(0), "{context}");
            for provider in providers {
                let dir = home(provider);
                let chosen = target == "all" || target == provider;
                if !chosen || operation.dry_run {
                    assert_eq!(tree(&dir), untouched, "{provider}: {context}");
                } else if operation.uninstall {
                    assert!(!dir.exists(), "{provider}: {context}");
                } else {
                    assert_eq!(tree(&dir), tree(&case.source()), "{provider}: {context}");
                }
            }
        }
    }
}
