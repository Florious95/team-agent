//! P0-EXC-PAUSE RED: the `paused` role declaration and seat state are removed
//! (user ruling 2026-12-03; replaces #460 / P0-H1-2 by removal, no compatibility
//! shim). No production source, the team schema or a public guide may still
//! define, read, write or document a paused seat. The explicit-stop fence that
//! `team-agent stop <agent>` writes is a different mechanism and must survive.
//!
//! RED on Base 004554320 (pause is implemented across the lifecycle, contract
//! runtime, CLI planner and compiler, and documented in the guides); GREEN once
//! it is excised. Source checks only: nothing is spawned or written.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};

fn crate_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn repo_root() -> PathBuf {
    crate_root().join("../..")
}

fn rel(path: &Path) -> String {
    path.strip_prefix(repo_root())
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

/// Production Rust sources: everything under `src/` except whole test files
/// (`tests/` directories, `tests.rs`, `*_tests.rs`, `*_red.rs`).
fn production_sources(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if path.is_dir() {
            if name != "tests" {
                production_sources(&path, out);
            }
        } else if name.ends_with(".rs")
            && name != "tests.rs"
            && !name.ends_with("_tests.rs")
            && !name.ends_with("_red.rs")
        {
            out.push(path);
        }
    }
}

fn files_with_extension(dir: &Path, extensions: &[&str], out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files_with_extension(&path, extensions, out);
        } else if path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| extensions.contains(&extension))
        {
            out.push(path);
        }
    }
}

/// The only `paus` words production may keep; neither is a seat state:
/// the direct-delivery retry backoff variable, and the worker prompt that
/// quotes "paused" as an example of an unchanged status notice not to answer.
fn unrelated_pause(path: &Path, line: &str, word: &str) -> bool {
    let file = rel(path);
    (file.ends_with("crates/team-agent/src/direct_delivery.rs") && word == "pause")
        || (file.ends_with("crates/team-agent/src/lifecycle/worker_command_context.rs")
            && line.contains("unchanged status notices (such as"))
}

#[test]
fn excise_pause_from_production_sources() {
    let mut files = Vec::new();
    production_sources(&crate_root().join("src"), &mut files);
    files.sort();
    assert!(files.len() > 100, "source walk found too few files: {}", files.len());
    let mut hits = Vec::new();
    for path in &files {
        let text = std::fs::read_to_string(path).unwrap();
        for (index, line) in text.lines().enumerate() {
            let paused = line.contains("暂停")
                || line
                    .split(|c: char| !(c.is_alphanumeric() || c == '_'))
                    .any(|word| {
                        word.to_ascii_lowercase().contains("paus")
                            && !unrelated_pause(path, line, word)
                    });
            if paused {
                hits.push(format!("{}:{}: {}", rel(path), index + 1, line.trim()));
            }
        }
    }
    assert!(
        hits.is_empty(),
        "the removed `paused` role/state is still defined, read, written or described in {} \
         production line(s); delete it (no compatibility reader, no retired-name refusal):\n{}",
        hits.len(),
        hits.iter().take(80).cloned().collect::<Vec<_>>().join("\n")
    );
}

#[test]
fn excise_pause_from_the_team_schema_and_public_guides() {
    let root = repo_root();
    let mut files = vec![
        root.join("README.md"),
        root.join("README.zh.md"),
        root.join("schemas/team.schema.json"),
    ];
    files_with_extension(&root.join("docs/reference"), &["md"], &mut files);
    files_with_extension(&root.join("skills/team-agent"), &["md", "json"], &mut files);
    files.sort();
    let mut hits = Vec::new();
    for path in &files {
        let text = std::fs::read_to_string(path).unwrap();
        for (index, line) in text.lines().enumerate() {
            let lower = line.to_lowercase();
            if lower.contains("paused") || lower.contains("unpause") {
                hits.push(format!("{}:{}: {}", rel(path), index + 1, line.trim()));
            }
        }
    }
    assert!(
        hits.is_empty(),
        "a public guide or the team schema still documents the removed paused seat ({} line(s)):\n{}",
        hits.len(),
        hits.join("\n")
    );
}

#[test]
fn guard_explicit_stop_fence_survives_the_pause_excision() {
    // `team-agent stop <agent>` persists `explicit_stop`; delivery, the CLI
    // planner, native stop/recovery and team restart must keep honouring it.
    for file in [
        "src/direct_delivery.rs",
        "src/cli/intent.rs",
        "src/cli/intent/runtime.rs",
        "src/contract_runtime/commands.rs",
        "src/contract_runtime/recovery.rs",
        "src/lifecycle/restart/rebuild.rs",
        "src/state/projection.rs",
    ] {
        let text = std::fs::read_to_string(crate_root().join(file)).unwrap();
        assert!(
            text.contains("explicit_stop"),
            "{file} no longer honours the explicit-stop fence; the pause excision must not touch it"
        );
    }
}
