//! purpose: guard the governance gate script itself (`scripts/gate.sh`): it runs its named
//! items in a fixed order, explains every failure, counts its items truthfully and can
//! never pass a cargo-backed item without running a real, non-ignored case.
//! contract: L2 `the gate script runs every named governance check on each change to main,
//! prints PASS or FAIL with a reason for each, and exits nonzero when any check fails`.
//! boundary: runs the real script read-only against this repository tree; `cargo` is a
//! stub on PATH that records its argv and prints a libtest summary, so no nested build runs. Whether each named case
//! passes is the gate job's business, not this file's.

#![cfg(unix)]
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

/// The items, in the order the contract fixes.
const EXPECTED_ITEMS: &[&str] = &[
    "reverse-edge-c2-status",
    "reverse-edge-c3-launch",
    "reverse-edge-c4-station",
    "reverse-edge-c5-cli-ports",
    "state-write-ratchet",
    "raw-read-scanner",
    "composite-source-guards",
    "t6-process-probe-reaper",
    "t7-cli-split",
    "line-count-ledger",
    "r6-hermetic-static-guard",
];

/// A test target that exactly one item names, so a planted failure has one owner.
const PLANTED_TARGET: &str = "t7s2_split_excision_red";
const PLANTED_ITEM: &str = "t7-cli-split";
const PLANTED_MESSAGE: &str = "stub cargo: planted failure";

/// What the stub does for the planted target. Every other call behaves like a green
/// libtest run of one case, because the gate may (and should) read cargo's summary.
#[derive(Clone, Copy)]
enum Plant {
    /// The selected case fails: libtest's FAILED summary and exit 101.
    Fails,
    /// Cargo exits 0 but runs no case (the selection matched only an ignored case).
    RunsNothing,
}

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct GateRun {
    exit: Option<i32>,
    stdout: String,
    stderr: String,
    cargo_calls: Vec<Vec<String>>,
}

#[derive(Debug)]
struct ItemLine {
    name: String,
    passed: bool,
    reasons: Vec<String>,
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("canonicalize repository root")
}

fn crate_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// Run the real gate with a recording `cargo` stub first on PATH. The gate's own
/// cargo wrapper empties the environment, so the stub's log path and planted target
/// are written into the stub itself rather than passed as variables.
fn run_gate(plant: Option<(&str, Plant)>) -> GateRun {
    let base = std::env::var_os("TEAM_AGENT_TEST_TMP")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let root = base.join(format!(
        "ta-gate-contract-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&root);
    let bin = root.join("bin");
    let home = root.join("home");
    let tmp = root.join("tmp");
    for dir in [&bin, &home, &tmp] {
        std::fs::create_dir_all(dir).expect("create gate contract dir");
    }
    let log = root.join("cargo-calls.log");
    let (planted, mode) = match plant {
        Some((target, Plant::Fails)) => (target, "fails"),
        Some((target, Plant::RunsNothing)) => (target, "runs-nothing"),
        None => ("", ""),
    };
    let stub = format!(
        "#!/bin/sh\n\
         printf '%s\\037' \"$@\" >> '{log}'\n\
         printf '\\n' >> '{log}'\n\
         planted='{planted}'\n\
         mode='{mode}'\n\
         prev=''\n\
         for arg in \"$@\"; do\n\
           if [ -n \"$planted\" ] && [ \"$prev\" = '--test' ] && [ \"$arg\" = \"$planted\" ]; then\n\
             if [ \"$mode\" = fails ]; then\n\
               echo '{message} for '\"$planted\" >&2\n\
               printf '\\nrunning 1 test\\ntest stub_case ... FAILED\\n\\ntest result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\\n'\n\
               exit 101\n\
             fi\n\
             printf '\\nrunning 1 test\\ntest stub_case ... ignored\\n\\ntest result: ok. 0 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.00s\\n'\n\
             exit 0\n\
           fi\n\
           prev=\"$arg\"\n\
         done\n\
         printf '\\nrunning 1 test\\ntest stub_case ... ok\\n\\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\\n'\n\
         exit 0\n",
        log = log.display(),
        message = PLANTED_MESSAGE,
    );
    let stub_path = bin.join("cargo");
    std::fs::write(&stub_path, stub).expect("write cargo stub");
    std::fs::set_permissions(&stub_path, std::fs::Permissions::from_mode(0o755))
        .expect("chmod cargo stub");

    let inherited = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into());
    let output = Command::new("bash")
        .arg(repo_root().join("scripts/gate.sh"))
        .env_clear()
        .env("HOME", &home)
        .env("PATH", format!("{}:{inherited}", bin.display()))
        .env("TMPDIR", &tmp)
        .env("TEAM_AGENT_TEST_TMP", &tmp)
        .env("CARGO_TARGET_DIR", root.join("target"))
        .env("LANG", "en_US.UTF-8")
        .env("USER", "gate-contract")
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .current_dir(&root)
        .output()
        .expect("spawn bash scripts/gate.sh");

    let cargo_calls = std::fs::read_to_string(&log)
        .unwrap_or_default()
        .lines()
        .map(|line| {
            line.split('\u{1f}')
                .filter(|arg| !arg.is_empty())
                .map(str::to_string)
                .collect()
        })
        .collect();
    let run = GateRun {
        exit: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        cargo_calls,
    };
    let _ = std::fs::remove_dir_all(&root);
    run
}

/// Item lines (`[PASS] name` / `[FAIL] name (exit=N)`) with the indented lines under them.
fn item_lines(stdout: &str) -> Vec<ItemLine> {
    let mut items: Vec<ItemLine> = Vec::new();
    let mut in_item = false;
    for line in stdout.lines() {
        let verdict = if let Some(rest) = line.strip_prefix("[PASS] ") {
            Some((true, rest))
        } else {
            line.strip_prefix("[FAIL] ").map(|rest| (false, rest))
        };
        match verdict {
            Some((_, rest)) if rest.starts_with("total") => in_item = false,
            Some((passed, rest)) => {
                let name = rest.split_whitespace().next().unwrap_or_default().to_string();
                items.push(ItemLine { name, passed, reasons: Vec::new() });
                in_item = true;
            }
            None if in_item && line.starts_with("  ") && !line.trim().is_empty() => {
                items.last_mut().unwrap().reasons.push(line.trim().to_string());
            }
            None => {}
        }
    }
    items
}

fn last_line(stdout: &str) -> &str {
    stdout.lines().rev().find(|line| !line.trim().is_empty()).unwrap_or("")
}

fn item_names(items: &[ItemLine]) -> Vec<&str> {
    items.iter().map(|item| item.name.as_str()).collect()
}

/// Every `[FAIL]` item line must be followed by at least one reason line.
fn silent_failures(items: &[ItemLine]) -> Vec<String> {
    items
        .iter()
        .filter(|item| !item.passed && item.reasons.is_empty())
        .map(|item| item.name.clone())
        .collect()
}

fn transcript(run: &GateRun) -> String {
    format!(
        "exit={:?}\n--- stdout ---\n{}\n--- stderr ---\n{}",
        run.exit, run.stdout, run.stderr
    )
}

fn declared_test_targets() -> Vec<String> {
    let manifest = std::fs::read_to_string(crate_root().join("Cargo.toml")).expect("read Cargo.toml");
    let mut targets = Vec::new();
    let mut in_test = false;
    for line in manifest.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_test = line == "[[test]]";
            continue;
        }
        if in_test {
            if let Some(value) = line.strip_prefix("name") {
                let value = value.trim_start().trim_start_matches('=').trim().trim_matches('"');
                targets.push(value.to_string());
            }
        }
    }
    targets
}

/// Source files of an integration test target: `tests/<t>.rs`, a declared `[[test]]` path,
/// and the target's own directory if it has one.
fn test_target_sources(target: &str) -> Option<Vec<PathBuf>> {
    let tests = crate_root().join("tests");
    let mut files = Vec::new();
    let single = tests.join(format!("{target}.rs"));
    if single.is_file() {
        files.push(single);
    } else if declared_test_targets().iter().any(|name| name == target) {
        let dir = tests.join(target);
        if dir.is_dir() {
            collect_rs(&dir, &mut files);
        }
    } else {
        return None;
    }
    Some(files)
}

fn collect_rs(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("read dir").filter_map(Result::ok) {
        let path = entry.path();
        if path.is_dir() {
            collect_rs(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

/// `a::b::c::case` in the library resolves to `src/a/b/c.rs` or `src/a/b/c/mod.rs`.
fn lib_case_source(case_path: &str) -> Option<(PathBuf, String)> {
    let mut segments: Vec<&str> = case_path.split("::").collect();
    if segments.len() < 2 {
        return None;
    }
    let case = segments.pop().unwrap().to_string();
    let rel = segments.join("/");
    let src = crate_root().join("src");
    [src.join(format!("{rel}.rs")), src.join(&rel).join("mod.rs")]
        .into_iter()
        .find(|path| path.is_file())
        .map(|path| (path, case))
}

enum CaseState {
    Missing,
    Ignored,
    Runs,
}

/// Find `fn <case>(` and read the attribute block directly above it.
fn case_state(files: &[PathBuf], case: &str) -> CaseState {
    let needle = format!("fn {case}(");
    for file in files {
        let source = std::fs::read_to_string(file).expect("read test source");
        let lines: Vec<&str> = source.lines().collect();
        for (index, line) in lines.iter().enumerate() {
            if !line.contains(&needle) {
                continue;
            }
            let ignored = lines[..index]
                .iter()
                .rev()
                .map(|line| line.trim())
                .take_while(|line| line.starts_with("#[") || line.starts_with("//") || line.is_empty())
                .any(|line| line.starts_with("#[ignore"));
            return if ignored { CaseState::Ignored } else { CaseState::Runs };
        }
    }
    CaseState::Missing
}

/// Problems with one recorded `cargo` invocation, each naming the clause it violates.
fn cargo_call_problems(call: &[String]) -> Vec<String> {
    let shown = call.join(" ");
    let mut problems = Vec::new();
    let (before, after) = match call.iter().position(|arg| arg == "--") {
        Some(split) => (&call[..split], &call[split + 1..]),
        None => (call, &[][..]),
    };
    if before.first().map(String::as_str) != Some("test") {
        problems.push(format!("`cargo {shown}`: a cargo-backed item must run `cargo test`"));
        return problems;
    }
    let mut target = None;
    let mut lib = false;
    let mut filter = None;
    let mut index = 1;
    while index < before.len() {
        match before[index].as_str() {
            "--test" => {
                target = before.get(index + 1).cloned();
                index += 2;
                continue;
            }
            "-p" | "--package" | "--manifest-path" | "--features" => {
                index += 2;
                continue;
            }
            "--lib" => lib = true,
            other if other.starts_with('-') => {}
            other => filter = Some(other.to_string()),
        }
        index += 1;
    }
    let exact = after.iter().any(|arg| arg == "--exact");
    let files = match (&target, lib) {
        (Some(name), _) => match test_target_sources(name) {
            Some(files) => files,
            None => {
                problems.push(format!(
                    "`cargo {shown}`: names test target `{name}`, which does not exist \
                     (clause: the gate never names a missing test target)"
                ));
                return problems;
            }
        },
        (None, true) => {
            let Some(case_path) = filter.as_deref() else {
                problems.push(format!("`cargo {shown}`: a --lib item must name its case path"));
                return problems;
            };
            match lib_case_source(case_path) {
                Some((file, _)) => vec![file],
                None => {
                    problems.push(format!(
                        "`cargo {shown}`: library case path `{case_path}` resolves to no source file \
                         (clause: every named case exists)"
                    ));
                    return problems;
                }
            }
        }
        (None, false) => {
            problems.push(format!(
                "`cargo {shown}`: names neither --test nor --lib, so a filter that matches nothing \
                 still exits 0 (clause: a cargo-backed item cannot pass without running its case)"
            ));
            return problems;
        }
    };
    if let Some(filter) = filter {
        if !exact {
            problems.push(format!(
                "`cargo {shown}`: case filter `{filter}` without --exact may match nothing or more \
                 than the named case"
            ));
        }
        let case = filter.rsplit("::").next().unwrap_or(&filter).to_string();
        match case_state(&files, &case) {
            CaseState::Missing => problems.push(format!(
                "`cargo {shown}`: case `{case}` does not exist in its target \
                 (clause: every named case exists)"
            )),
            CaseState::Ignored => problems.push(format!(
                "`cargo {shown}`: case `{case}` is #[ignore]d, so the item passes without running it \
                 (clause: the gate never names an ignored case)"
            )),
            CaseState::Runs => {}
        }
    }
    problems
}

#[test]
fn every_cargo_backed_item_names_an_existing_target_and_a_case_that_runs() {
    let run = run_gate(None);
    assert!(
        !run.cargo_calls.is_empty(),
        "the gate made no cargo call through the stub; cannot check its cargo-backed items\n{}",
        transcript(&run)
    );
    let problems: Vec<String> = run.cargo_calls.iter().flat_map(|call| cargo_call_problems(call)).collect();
    assert!(
        problems.is_empty(),
        "gate.sh: a cargo-backed item cannot pass without running its case — every named test target \
         must exist and every named case must exist and not be #[ignore]d.\n{}\n\n{}",
        problems.join("\n"),
        transcript(&run)
    );
}

#[test]
fn with_every_case_green_the_gate_passes_the_tree_and_counts_each_item() {
    let run = run_gate(None);
    let items = item_lines(&run.stdout);
    let mut problems = Vec::new();
    if item_names(&items) != EXPECTED_ITEMS {
        problems.push(format!(
            "items ran as {:?}; the contract fixes this order: {:?}",
            item_names(&items),
            EXPECTED_ITEMS
        ));
    }
    let silent = silent_failures(&items);
    if !silent.is_empty() {
        problems.push(format!(
            "[FAIL] lines with no reason line under them: {silent:?} (clause: every FAIL is followed by \
             at least one indented line that says why)"
        ));
    }
    let failed: Vec<&str> = items.iter().filter(|item| !item.passed).map(|item| item.name.as_str()).collect();
    if !failed.is_empty() {
        problems.push(format!(
            "with every cargo-backed case stubbed green, these items still fail on this tree: {failed:?} \
             (clause: on a conforming tree every item passes)"
        ));
    }
    let expected_total = format!("[PASS] total ({} gates)", items.len());
    if run.exit != Some(0) || last_line(&run.stdout) != expected_total {
        problems.push(format!(
            "last line {:?} with exit {:?}; expected {expected_total:?} with exit 0 (clause: the total \
             counts every item that ran)",
            last_line(&run.stdout),
            run.exit
        ));
    }
    assert!(problems.is_empty(), "gate.sh contract:\n{}\n\n{}", problems.join("\n"), transcript(&run));
}

#[test]
fn a_planted_case_failure_fails_only_its_item_with_a_reason_and_every_item_still_runs() {
    let run = run_gate(Some((PLANTED_TARGET, Plant::Fails)));
    let items = item_lines(&run.stdout);
    let mut problems = Vec::new();
    if item_names(&items) != EXPECTED_ITEMS {
        problems.push(format!(
            "items ran as {:?}; every item must still run, in order: {:?}",
            item_names(&items),
            EXPECTED_ITEMS
        ));
    }
    let silent = silent_failures(&items);
    if !silent.is_empty() {
        problems.push(format!(
            "[FAIL] lines with no reason line under them: {silent:?} (clause: every FAIL is followed by \
             at least one indented line that says why)"
        ));
    }
    let failed: Vec<&str> = items.iter().filter(|item| !item.passed).map(|item| item.name.as_str()).collect();
    if failed != [PLANTED_ITEM] {
        problems.push(format!(
            "failed items {failed:?}; a planted failure in `{PLANTED_TARGET}` must fail exactly `{PLANTED_ITEM}`"
        ));
    }
    match items.iter().find(|item| item.name == PLANTED_ITEM) {
        Some(item) if item.reasons.iter().any(|reason| reason.contains(PLANTED_MESSAGE)) => {}
        _ => problems.push(format!(
            "`{PLANTED_ITEM}` does not show the planted cargo failure as its reason"
        )),
    }
    let expected_total = format!("[FAIL] total ({} gate(s) failed)", failed.len().max(1));
    if run.exit != Some(1) || last_line(&run.stdout) != "[FAIL] total (1 gate(s) failed)" {
        problems.push(format!(
            "last line {:?} with exit {:?}; expected \"[FAIL] total (1 gate(s) failed)\" with exit 1 \
             (clause: the total counts the failed items; observed failures imply {expected_total:?})",
            last_line(&run.stdout),
            run.exit
        ));
    }
    assert!(problems.is_empty(), "gate.sh contract:\n{}\n\n{}", problems.join("\n"), transcript(&run));
}

#[test]
fn a_selection_that_runs_no_case_fails_its_item_with_a_reason() {
    let run = run_gate(Some((PLANTED_TARGET, Plant::RunsNothing)));
    let items = item_lines(&run.stdout);
    let mut problems = Vec::new();
    match items.iter().find(|item| item.name == PLANTED_ITEM) {
        Some(item) if !item.passed && !item.reasons.is_empty() => {}
        Some(item) if item.passed => problems.push(format!(
            "`{PLANTED_ITEM}` passed although cargo ran no case for `{PLANTED_TARGET}` (clause: a cargo-backed \
             item cannot pass without running its case)"
        )),
        Some(_) => problems.push(format!("`{PLANTED_ITEM}` failed without a reason line")),
        None => problems.push(format!("`{PLANTED_ITEM}` did not run")),
    }
    if item_names(&items) != EXPECTED_ITEMS {
        problems.push(format!(
            "items ran as {:?}; every item must still run, in order: {:?}",
            item_names(&items),
            EXPECTED_ITEMS
        ));
    }
    if run.exit != Some(1) {
        problems.push(format!("exit {:?}; a failed item must make the gate exit 1", run.exit));
    }
    assert!(problems.is_empty(), "gate.sh contract:\n{}\n\n{}", problems.join("\n"), transcript(&run));
}
