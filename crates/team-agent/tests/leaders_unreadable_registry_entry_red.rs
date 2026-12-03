//! P0-H3-8 RED (LE21): an unreadable leader-registry entry is reported and
//! pruned, never skipped silently.
//!
//! Contract (L2 `leaders-lists-registrations-checked-against-workspace-state-
//! and-prunes-only-proven-retirement`): every `*.json` file under
//! `~/.team-agent/leaders` whose name does not start with a dot is read; a file
//! that does not parse as a registry entry is a STALE row with `stale_reason`
//! `registry_entry_unreadable` that names the file, shown by `--all` and
//! `--stale`, counted by the default view's hidden-stale footer, and it is a
//! prune candidate identified by its `file`. Listing writes nothing.
//!
//! Hermetic: the shipped binary runs with a cleared environment, a private
//! HOME and a private cwd; no tmux, provider or real registry is touched.

#![cfg(unix)]
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

const CORRUPT_FILE: &str = "0123456789ab__broken.json";
const CORRUPT_BYTES: &[u8] = b"{not json";

struct Case {
    root: PathBuf,
    home: PathBuf,
    cwd: PathBuf,
}

impl Drop for Case {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

impl Case {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let base = std::env::var_os("TEAM_AGENT_TEST_TMP")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let root = base.join(format!(
            "le21-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        let home = root.join("home");
        let cwd = root.join("cwd");
        fs::create_dir_all(home.join(".team-agent/leaders")).unwrap();
        fs::create_dir_all(&cwd).unwrap();
        fs::write(registry_dir(&home).join(CORRUPT_FILE), CORRUPT_BYTES).unwrap();
        Self { root, home, cwd }
    }

    fn corrupt_path(&self) -> PathBuf {
        registry_dir(&self.home).join(CORRUPT_FILE)
    }

    fn leaders(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_team-agent"))
            .arg("leaders")
            .args(args)
            .current_dir(&self.cwd)
            .env_clear()
            .env("HOME", &self.home)
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .env("TMPDIR", &self.root)
            .env("TMUX_TMPDIR", &self.root)
            .env("TEAM_AGENT_TEST_TMP", &self.root)
            .output()
            .expect("run team-agent leaders")
    }
}

fn registry_dir(home: &Path) -> PathBuf {
    home.join(".team-agent/leaders")
}

fn json_of(label: &str, out: &Output) -> Value {
    assert!(out.status.success(), "{label}: listing must exit 0; {out:?}");
    serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("{label}: stdout is not JSON ({e}); {out:?}"))
}

fn names_file(value: &Value) -> bool {
    match value {
        Value::String(text) => text.contains(CORRUPT_FILE),
        Value::Array(items) => items.iter().any(names_file),
        Value::Object(fields) => fields.values().any(names_file),
        _ => false,
    }
}

fn unreadable_rows(listing: &Value) -> Vec<Value> {
    listing["leaders"]
        .as_array()
        .expect("leaders array")
        .iter()
        .filter(|row| names_file(row))
        .cloned()
        .collect()
}

#[test]
fn le21_all_and_stale_views_report_an_unreadable_entry_as_stale_naming_the_file() {
    for view in ["--all", "--stale"] {
        let case = Case::new("views");
        let listing = json_of(view, &case.leaders(&[view, "--json"]));
        let rows = unreadable_rows(&listing);
        assert_eq!(
            rows.len(),
            1,
            "LE21 `leaders {view} --json`: a registry file that does not parse must be a STALE row \
             naming the file, never skipped silently; listing={listing}"
        );
        assert_eq!(
            rows[0]["status"], "STALE",
            "LE21 {view}: unreadable entry row status; row={}", rows[0]
        );
        assert_eq!(
            rows[0]["stale_reason"], "registry_entry_unreadable",
            "LE21 {view}: unreadable entry stale_reason; row={}", rows[0]
        );
        assert_eq!(
            fs::read(case.corrupt_path()).unwrap(),
            CORRUPT_BYTES,
            "LE21 {view}: listing writes no registry file"
        );
    }
}

#[test]
fn le21_default_view_counts_the_unreadable_entry_in_its_hidden_stale_footer() {
    let case = Case::new("footer");
    let out = case.leaders(&[]);
    assert!(out.status.success(), "LE21 default view exits 0; {out:?}");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains("hidden 1 stale entries"),
        "LE21 default `leaders`: an unreadable entry is counted in the footer \
         `hidden <n> stale entries; use --stale to view or --prune to clean`; stdout={text}"
    );
}

#[test]
fn le21_prune_dry_run_lists_the_unreadable_entry_as_a_candidate_by_file_and_removes_nothing() {
    let case = Case::new("prune");
    let value = json_of("prune --dry-run", &case.leaders(&["--prune", "--dry-run", "--json"]));
    let prune = &value["prune"];
    assert_eq!(prune["dry_run"], true, "dry run flag; value={value}");
    let candidates = prune["candidates"].as_array().expect("candidates array");
    let hit = candidates
        .iter()
        .find(|item| item["reason"] == "registry_entry_unreadable")
        .unwrap_or_else(|| {
            panic!(
                "LE21 `leaders --prune --dry-run --json`: an unreadable entry file is a prune \
                 candidate with reason registry_entry_unreadable; prune={prune}"
            )
        });
    assert!(
        hit["file"].as_str().is_some_and(|file| file.contains(CORRUPT_FILE)),
        "LE21: the unreadable candidate carries its `file`; item={hit}"
    );
    assert_eq!(
        fs::read(case.corrupt_path()).unwrap(),
        CORRUPT_BYTES,
        "LE21: --dry-run removes nothing"
    );
}
