//! T7 Slice 2 — structural RED contract for the CLI physical split and the
//! legacy excision.
//!
//! Spec: `.team/artifacts/t7-slice2/DEV-PLAN.md`:
//! - §2.1 target layout, §2.2 dependency direction, §2.3 constraints C1–C13;
//! - §3 excision list X1–X9, typed prepared dispatch §3.3, fail-closed rules F1–F8;
//! - §7.1 R1–R9.
//!
//! Pure source scan: no process, no tmux, no CLI. Each check collects every
//! violation first and prints it with `file:line`, so the dev seat can act on
//! the log alone.
//!
//! Views used by the scans:
//! - *raw*: the file text as-is (doc / scaffold-comment scans);
//! - *masked*: comments AND string/char literals blanked (identifier scans);
//! - *code*: comments blanked, string literals kept (literal scans);
//! - *production*: `code`/`masked` minus test-only files and `#[cfg(test)]` items.
//!   All views keep one ASCII byte per source char, so offsets agree.
#![allow(dead_code)]

use std::path::{Path, PathBuf};

// ───────────────────────────── source helpers ─────────────────────────────

fn crate_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// One output byte per input char. `keep_strings=false` blanks literals too.
fn scrub(source: &str, keep_strings: bool) -> String {
    let chars: Vec<char> = source.chars().collect();
    let mut out = String::with_capacity(chars.len());
    let blank = |c: char| if c == '\n' { '\n' } else { ' ' };
    let ascii = |c: char| if c.is_ascii() { c } else { '?' };
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        if c == '/' && next == Some('/') {
            while i < chars.len() && chars[i] != '\n' {
                out.push(' ');
                i += 1;
            }
        } else if c == '/' && next == Some('*') {
            let mut depth = 0;
            while i < chars.len() {
                if chars[i] == '/' && chars.get(i + 1) == Some(&'*') {
                    depth += 1;
                    out.push_str("  ");
                    i += 2;
                } else if chars[i] == '*' && chars.get(i + 1) == Some(&'/') {
                    depth -= 1;
                    out.push_str("  ");
                    i += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    out.push(blank(chars[i]));
                    i += 1;
                }
            }
        } else if (c == 'r' || (c == 'b' && next == Some('r')))
            && !i
                .checked_sub(1)
                .and_then(|p| chars.get(p))
                .is_some_and(|p| p.is_alphanumeric() || *p == '_')
            && {
                let mut j = if c == 'b' { i + 2 } else { i + 1 };
                while chars.get(j) == Some(&'#') {
                    j += 1;
                }
                chars.get(j) == Some(&'"')
            }
        {
            let mut j = if c == 'b' { i + 2 } else { i + 1 };
            let mut hashes = 0;
            while chars[j] == '#' {
                hashes += 1;
                j += 1;
            }
            j += 1;
            for k in i..j {
                out.push(if keep_strings { ascii(chars[k]) } else { ' ' });
            }
            i = j;
            while i < chars.len() {
                if chars[i] == '"' && (1..=hashes).all(|k| chars.get(i + k) == Some(&'#')) {
                    for k in 0..=hashes {
                        out.push(if keep_strings { ascii(chars[i + k]) } else { ' ' });
                    }
                    i += hashes + 1;
                    break;
                }
                out.push(if keep_strings { ascii(chars[i]) } else { blank(chars[i]) });
                i += 1;
            }
        } else if c == '"' {
            out.push(if keep_strings { '"' } else { ' ' });
            i += 1;
            while i < chars.len() {
                if chars[i] == '\\' {
                    out.push(if keep_strings { '\\' } else { ' ' });
                    if let Some(escaped) = chars.get(i + 1) {
                        out.push(if keep_strings { ascii(*escaped) } else { blank(*escaped) });
                    }
                    i += 2;
                    continue;
                }
                if chars[i] == '"' {
                    out.push(if keep_strings { '"' } else { ' ' });
                    i += 1;
                    break;
                }
                out.push(if keep_strings { ascii(chars[i]) } else { blank(chars[i]) });
                i += 1;
            }
        } else if c == '\'' {
            let close = if next == Some('\\') {
                (i + 3..chars.len().min(i + 13)).find(|&j| chars[j] == '\'')
            } else if chars.get(i + 2) == Some(&'\'') {
                Some(i + 2)
            } else {
                None
            };
            match close {
                Some(end) => {
                    for k in i..=end {
                        out.push(if keep_strings { ascii(chars[k]) } else { ' ' });
                    }
                    i = end + 1;
                }
                None => {
                    out.push(c);
                    i += 1;
                }
            }
        } else {
            out.push(ascii(c));
            i += 1;
        }
    }
    out
}

fn is_ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn word_offsets(text: &str, word: &str) -> Vec<usize> {
    text.match_indices(word)
        .filter(|(at, _)| {
            !text[..*at].chars().next_back().is_some_and(is_ident)
                && !text[at + word.len()..].chars().next().is_some_and(is_ident)
        })
        .map(|(at, _)| at)
        .collect()
}

fn line_of(text: &str, offset: usize) -> usize {
    text[..offset].matches('\n').count() + 1
}

/// Inclusive end of the brace block opening at/after `from`, or the next `;`
/// when the item has no body.
fn item_end(text: &str, from: usize) -> usize {
    let open = text[from..].find('{').map(|at| from + at);
    let semi = text[from..].find(';').map(|at| from + at);
    match (open, semi) {
        (Some(open), Some(semi)) if semi < open => semi,
        (Some(open), _) => {
            let mut depth = 0usize;
            for (offset, c) in text[open..].char_indices() {
                match c {
                    '{' => depth += 1,
                    '}' => {
                        depth -= 1;
                        if depth == 0 {
                            return open + offset;
                        }
                    }
                    _ => {}
                }
            }
            text.len() - 1
        }
        (None, Some(semi)) => semi,
        (None, None) => text.len().saturating_sub(1),
    }
}

/// Offsets of `fn|struct|enum|trait|const|static|type NAME` declarations.
fn declaration_offsets(masked: &str, name: &str) -> Vec<usize> {
    word_offsets(masked, name)
        .into_iter()
        .filter(|at| {
            let before = masked[..*at].trim_end();
            ["fn", "struct", "enum", "trait", "const", "static", "type"]
                .iter()
                .any(|keyword| {
                    before.ends_with(keyword)
                        && !before[..before.len() - keyword.len()].ends_with(is_ident)
                })
        })
        .collect()
}

/// Body text of the first `fn NAME` declaration (masked view).
fn fn_body<'a>(masked: &'a str, name: &str) -> Option<&'a str> {
    let at = declaration_offsets(masked, name)
        .into_iter()
        .find(|at| masked[..*at].trim_end().ends_with("fn"))?;
    let end = item_end(masked, at);
    Some(&masked[at..=end])
}

fn is_test_file(relative: &str) -> bool {
    relative.contains("/tests/")
        || relative.ends_with("/tests.rs")
        || relative.ends_with("_tests.rs")
        || relative.ends_with("_red.rs")
        || relative.ends_with("_test_support.rs")
        || relative.contains("/test_support/")
}

/// Byte ranges of items gated by `#[cfg(test)]` / `#[cfg(all(test, ...))]`.
fn cfg_test_regions(masked: &str) -> Vec<(usize, usize)> {
    let mut regions = Vec::new();
    for (at, _) in masked.match_indices("#[cfg(") {
        let rest = &masked[at + 6..];
        if rest.starts_with("test)") || rest.starts_with("all(test") {
            let attr_end = at + masked[at..].find(']').unwrap_or(0);
            regions.push((at, item_end(masked, attr_end + 1)));
        }
    }
    regions
}

fn blank_ranges(text: &str, ranges: &[(usize, usize)]) -> String {
    let mut bytes = text.as_bytes().to_vec();
    for (start, end) in ranges {
        for b in &mut bytes[*start..=(*end).min(text.len() - 1)] {
            if *b != b'\n' {
                *b = b' ';
            }
        }
    }
    String::from_utf8(bytes).expect("ascii view")
}

struct Src {
    /// Relative to the crate root, e.g. `src/cli/mod.rs`.
    rel: String,
    /// Unmodified file text (doc/comment scans).
    raw: String,
    lines: usize,
    /// Comments and literals blanked.
    masked: String,
    /// Comments blanked, literals kept, test regions blanked; empty for test files.
    production: String,
    /// Masked, test regions blanked; empty for test files.
    production_masked: String,
}

impl Src {
    fn load(path: &Path) -> Self {
        let raw = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
        let rel = path
            .strip_prefix(crate_root())
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        let masked = scrub(&raw, false);
        let code = scrub(&raw, true);
        assert_eq!(masked.len(), code.len(), "scrub views must align for {rel}");
        let (production, production_masked) = if is_test_file(&rel) {
            (String::new(), String::new())
        } else {
            let regions = cfg_test_regions(&masked);
            (blank_ranges(&code, &regions), blank_ranges(&masked, &regions))
        };
        Self { lines: raw.lines().count(), rel, raw, masked, production, production_masked }
    }
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

fn sources() -> &'static [Src] {
    static SOURCES: std::sync::OnceLock<Vec<Src>> = std::sync::OnceLock::new();
    SOURCES.get_or_init(|| {
        let mut files = Vec::new();
        rust_files(&crate_root().join("src"), &mut files);
        files.sort();
        files.iter().map(|path| Src::load(path)).collect()
    })
}

fn src(rel: &str) -> Option<&'static Src> {
    sources().iter().find(|s| s.rel == rel)
}

fn src_under(prefix: &str) -> Vec<&'static Src> {
    sources().iter().filter(|s| s.rel.starts_with(prefix)).collect()
}

fn report(rule: &str, violations: &[String]) {
    assert!(
        violations.is_empty(),
        "\n[{rule}] {} violation(s) — see .team/artifacts/t7-slice2/DEV-PLAN.md:\n  - {}\n",
        violations.len(),
        violations.join("\n  - ")
    );
}

// ───────────────────────────── T7 layout model ─────────────────────────────

const CLI_MOD: &str = "src/cli/mod.rs";
const LIFECYCLE_ROOT: &str = "src/cli/lifecycle_port.rs";
const LIFECYCLE_DIR: &str = "src/cli/lifecycle_port/";
const LIFECYCLE_TESTS_DIR: &str = "src/cli/lifecycle_port/tests/";
const DIAGNOSE_PORT: &str = "src/cli/diagnose_port.rs";
const LEADER_PORT: &str = "src/cli/leader_port.rs";
const GUIDANCE: &str = "src/cli/guidance.rs";

/// Port root files plus the neutral helper leaf (§2.1, §2.2).
const PORT_ROOTS: &[&str] = &[LIFECYCLE_ROOT, DIAGNOSE_PORT, LEADER_PORT, GUIDANCE];

/// Per-file line ceilings from §2.1 (every other port file: 500).
const SIZE_BOUNDS: &[(&str, usize)] = &[
    (LIFECYCLE_ROOT, 150),
    (GUIDANCE, 150),
    (DIAGNOSE_PORT, 130),
    (LEADER_PORT, 380),
    // P2-A: the single sanctioned >500 file holds the verbatim 620-line closure.
    ("src/cli/lifecycle_port/shutdown_run.rs", 660),
];

/// Declarations pinned to an exact file by an existing guard (§2.3).
const PINNED_DECLARATIONS: &[(&str, &str, &str)] = &[
    ("src/cli/lifecycle_port/shutdown.rs", "shutdown_with_transport", "C13 stage3 reach baseline"),
    ("src/cli/lifecycle_port/shutdown_run.rs", "shutdown_with_transport_and_state", "P2-A"),
    ("src/cli/lifecycle_port/agent_ops.rs", "remove_agent", "C7 contract_runtime/commands.rs include_str"),
    ("src/cli/lifecycle_port/agent_ops.rs", "reset_agent", "C7 contract_runtime/commands.rs include_str"),
    ("src/cli/lifecycle_port/tests/kill_audit.rs", "audit_write_failure_skips_destructive_kill", "C12 stage1/stage2 SURVIVORS"),
];

/// The five neutral CLI text helpers owned by `cli/guidance.rs` (§2.1, P4).
const GUIDANCE_HELPERS: &[&str] = &[
    "shell_quote",
    "split_shell_argv",
    "append_send_guidance",
    "send_command",
    "leader_claim_action",
];

/// X1/X2: the legacy default doctor and its private helpers (diagnose_port).
const X1_X2_DIAGNOSE_PORT_ITEMS: &[&str] = &[
    "explicit_doctor_team_dir",
    "legacy_current_team_check",
    "has_doctor_team_context",
    "workspace_has_any_entry",
    "secret_scan",
    "SECRET_SCAN_MAX_DEPTH",
    "SECRET_SCAN_MAX_ENTRIES",
    "SECRET_SCAN_MAX_FILE_BYTES",
    "scan_secret_dir",
    "scan_secret_file",
    "secret_assignment_key",
    "which_path",
    "coordinator_not_required_value",
];

/// X4: adapters.rs residue of the unreachable default-doctor branch.
const X4_ADAPTERS_ITEMS: &[&str] = &[
    "unified_default_doctor_report",
    "merge_report_array",
    "append_issue_repair",
];

/// X5: the cli/diagnose.rs legacy runtime-diagnosis chain (compiler closure).
const X5_DIAGNOSE_ITEMS: &[&str] = &[
    "classify_tmux_server_error",
    "recorded_mux_pane",
    "explicit_window_name",
    "is_public_window_name",
    "window_name_reconciles",
    "worker_window_is_missing",
    "diagnose_runtime_with_workspace",
    "diagnose_runtime_for_workspace",
    "TEAM_SPEC_OR_RUNTIME_MISSING",
    "TEAM_SPEC_OR_RUNTIME_MISSING_REPAIR",
    "workspace_has_existing_team_runtime",
    "push_issue_repair",
    "append_registry_channel_unbound_issue",
    "LEADER_NOT_ATTACHED",
    "LEADER_NOT_ATTACHED_REPAIR",
    "receiver_has_empty_attached_pane",
    "selected_or_top_receiver",
    "team_has_initialized_runtime",
    "existing_team_binding_issue",
    "append_live_leader_workspace_mismatch_issue",
    "live_leader_workspace_mismatch",
    "append_runtime_bindings_stale_after_boot_issue",
    "append_legacy_snapshot_issue",
    "topology_repair_hint",
    "leader_pane_and_provider",
    "leader_receiver_attached",
    "recovery_hint",
    "build_profile_smoke_check_for_team",
    "aggregate_profile_smoke_checks",
    "copy_optional_field",
    "count_dir_entries",
    "provider_doctor_checks",
    "provider_command",
];

/// X3: `#[cfg(test)]` shims inside the production diagnose port.
const X3_TEST_SHIMS: &[&str] = &["comms_selftest", "orphan_gate", "cleanup_orphans"];

const STALE_SCAFFOLD_MARKERS: &[&str] = &["unimplemented!", "ROUND-0", "PLACEHOLDER", "CROSS-LANE"];

fn exists(rel: &str) -> bool {
    crate_root().join(rel).exists()
}

/// Port production files: the existing port roots plus every non-test file
/// under `cli/lifecycle_port/`.
fn port_production_files() -> Vec<&'static Src> {
    let mut files: Vec<&'static Src> = PORT_ROOTS.iter().filter_map(|rel| src(rel)).collect();
    files.extend(
        src_under(LIFECYCLE_DIR)
            .into_iter()
            .filter(|s| !s.rel.starts_with(LIFECYCLE_TESTS_DIR)),
    );
    files
}

fn missing_port_roots() -> Vec<String> {
    PORT_ROOTS
        .iter()
        .filter(|rel| !exists(rel))
        .map(|rel| format!("{rel} is missing (§2.1 target layout)"))
        .collect()
}

/// `(start, inclusive end)` of the first `fn NAME` item in the masked view.
fn fn_range(masked: &str, name: &str) -> Option<(usize, usize)> {
    let at = declaration_offsets(masked, name)
        .into_iter()
        .find(|at| masked[..*at].trim_end().ends_with("fn"))?;
    Some((at, item_end(masked, at)))
}

/// Offsets of `IDENT::` path uses of `word` (e.g. `adapters::`).
fn path_uses(masked: &str, word: &str) -> Vec<usize> {
    word_offsets(masked, word)
        .into_iter()
        .filter(|at| masked[at + word.len()..].trim_start().starts_with("::"))
        .collect()
}

/// Offsets of wildcard match arms (`_ =>`).
fn wildcard_arms(masked: &str) -> Vec<usize> {
    masked
        .match_indices("=>")
        .filter_map(|(at, _)| {
            let before = masked[..at].trim_end();
            let is_wild = before.ends_with('_')
                && !before[..before.len() - 1].chars().next_back().is_some_and(is_ident);
            is_wild.then_some(at)
        })
        .collect()
}

/// Lint names suppressed by any `allow(...)` / `#[expect(...)]` list in `code`.
fn suppressed_lints(code: &str, lints: &[&str]) -> Vec<(usize, String)> {
    let mut hits = Vec::new();
    let openers: Vec<usize> = code
        .match_indices("allow(")
        .map(|(at, _)| at + "allow(".len())
        .chain(code.match_indices("[expect(").map(|(at, _)| at + "[expect(".len()))
        .chain(code.match_indices("![expect(").map(|(at, _)| at + "![expect(".len()))
        .collect();
    for open in openers {
        let Some(close) = code[open..].find(')').map(|end| open + end) else { continue };
        let list = &code[open..close];
        for lint in lints {
            if !word_offsets(list, lint).is_empty() {
                hits.push((open, (*lint).to_string()));
            }
        }
    }
    hits
}

/// Number of top-level parameters of the first `fn NAME` (None when absent).
fn fn_param_count(masked: &str, name: &str) -> Option<usize> {
    let (at, _) = fn_range(masked, name)?;
    let open = at + masked[at..].find('(')?;
    let mut depth = 0i32;
    let mut params = 0usize;
    let mut has_token = false;
    for c in masked[open..].chars() {
        match c {
            '(' | '<' | '[' => {
                depth += 1;
                if depth > 1 {
                    has_token = true;
                }
            }
            ')' | '>' | ']' => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
            ',' if depth == 1 => {
                if has_token {
                    params += 1;
                }
                has_token = false;
            }
            c if !c.is_whitespace() && depth >= 1 => has_token = true,
            _ => {}
        }
    }
    if has_token {
        params += 1;
    }
    Some(params)
}

// ───────────────────────────── R1 · module root ─────────────────────────────

#[test]
fn r1_cli_mod_is_a_pure_module_root() {
    // DEV-PLAN F1 / §2.1: cli/mod.rs = //! doc, mod decls, pub re-exports, the three
    // reminder consts. Zero fn, zero impl, no inline `mod x { … }`, ≤ 120 lines.
    let mut violations = Vec::new();
    let root = src(CLI_MOD).expect("src/cli/mod.rs must remain a file (C1)");
    if root.lines > 120 {
        violations.push(format!("{CLI_MOD} has {} lines > 120 (pure module root)", root.lines));
    }
    for at in word_offsets(&root.masked, "fn") {
        let rest = root.masked[at + 2..].trim_start();
        let name: String = rest.chars().take_while(|c| is_ident(*c)).collect();
        if !name.is_empty() {
            violations.push(format!(
                "{CLI_MOD}:{} declares `fn {name}` — F1: the module root holds no fn; move it to its port or cli/guidance.rs",
                line_of(&root.masked, at)
            ));
        }
    }
    for at in word_offsets(&root.masked, "impl") {
        violations.push(format!("{CLI_MOD}:{} has an `impl` — F1", line_of(&root.masked, at)));
    }
    for at in word_offsets(&root.masked, "mod") {
        let rest = &root.masked[at + 3..];
        let name: String = rest.trim_start().chars().take_while(|c| is_ident(*c)).collect();
        if name.is_empty() {
            continue;
        }
        let inline = match (rest.find('{'), rest.find(';')) {
            (Some(open), Some(semi)) => open < semi,
            (Some(_), None) => true,
            _ => false,
        };
        if inline {
            violations.push(format!(
                "{CLI_MOD}:{} declares inline `mod {name} {{ … }}` — F1: move it to src/cli/{name}.rs",
                line_of(&root.masked, at)
            ));
        }
    }
    for port in ["lifecycle_port", "diagnose_port", "leader_port", "guidance"] {
        let declared = word_offsets(&root.masked, port).into_iter().any(|at| {
            root.masked[..at].trim_end().ends_with("mod")
                && root.masked[at + port.len()..].trim_start().starts_with(';')
        });
        if !declared {
            violations.push(format!("{CLI_MOD} does not declare the file module `mod {port};` (§2.1)"));
        }
    }
    report("R1 cli/mod.rs is a pure module root", &violations);
}

// ───────────────────────────── R2 · layout & bounds ─────────────────────────────

#[test]
fn r2_port_files_exist_are_bounded_and_hold_no_tests() {
    // DEV-PLAN §2.1 / F6 / F8 / C4 / C7 / C12 / C13 / P2-A.
    let mut violations = missing_port_roots();
    if !crate_root().join(LIFECYCLE_TESTS_DIR).is_dir() {
        violations.push(format!("{LIFECYCLE_TESTS_DIR} is missing — moved inline tests live under a `tests` dir (C4)"));
    }
    for (rel, name, why) in PINNED_DECLARATIONS {
        match src(rel) {
            None => violations.push(format!("{rel} is missing; it must declare `{name}` ({why})")),
            Some(s) if declaration_offsets(&s.masked, name).is_empty() => {
                violations.push(format!("{rel} does not declare `{name}` ({why})"))
            }
            Some(_) => {}
        }
    }
    let mut bounded: Vec<&'static Src> = PORT_ROOTS.iter().filter_map(|rel| src(rel)).collect();
    bounded.extend(src_under(LIFECYCLE_DIR));
    for s in bounded {
        let ceiling = SIZE_BOUNDS
            .iter()
            .find(|(rel, _)| *rel == s.rel)
            .map_or(500, |(_, max)| *max);
        if s.lines > ceiling {
            violations.push(format!("{} has {} lines > {ceiling}", s.rel, s.lines));
        }
    }
    for s in port_production_files() {
        for (at, _) in s.masked.match_indices("#[test]") {
            violations.push(format!(
                "{}:{} holds a #[test] — F6: port tests live under {LIFECYCLE_TESTS_DIR}",
                s.rel,
                line_of(&s.masked, at)
            ));
        }
    }
    report("R2 port files exist, are bounded and hold no tests", &violations);
}

// ───────────────────────────── R3 · lint honesty ─────────────────────────────

#[test]
fn r3_cli_production_suppresses_no_dead_code_and_ports_deny_it() {
    // DEV-PLAN F2 / F3 / X6 / X8: no allow(dead_code|unused_imports|unused_variables)
    // in any production file under src/cli/; port roots carry the deny header.
    let lints = ["dead_code", "unused_imports", "unused_variables"];
    let mut violations = Vec::new();
    for s in src_under("src/cli/").into_iter().filter(|s| !s.production.is_empty()) {
        for (at, lint) in suppressed_lints(&s.production, &lints) {
            violations.push(format!(
                "{}:{} suppresses `{lint}` — F2: fix the item instead of hiding it",
                s.rel,
                line_of(&s.production, at)
            ));
        }
    }
    violations.extend(missing_port_roots());
    for rel in PORT_ROOTS {
        let Some(s) = src(rel) else { continue };
        let denies_all = s.masked.match_indices("#![deny(").any(|(at, _)| {
            let open = at + "#![deny(".len();
            let close = s.masked[open..].find(')').map_or(s.masked.len(), |end| open + end);
            lints.iter().all(|lint| !word_offsets(&s.masked[open..close], lint).is_empty())
        });
        if !denies_all {
            violations.push(format!("{rel} lacks `#![deny(dead_code, unused_imports, unused_variables)]` (F3)"));
        }
    }
    report("R3 cli production is lint-honest", &violations);
}

// ───────────────────────────── R4 · decoupling ─────────────────────────────

#[test]
fn r4_ports_import_explicitly_and_never_reach_presentation() {
    // DEV-PLAN §2.2 / F4 / P4.
    let mut violations = missing_port_roots();
    if !crate_root().join(LIFECYCLE_DIR).is_dir() {
        violations.push(format!("{LIFECYCLE_DIR} is missing (§2.1)"));
    }
    for s in port_production_files() {
        let compact: String = s.masked.chars().filter(|c| !c.is_whitespace()).collect();
        if compact.contains("usesuper::*;") {
            violations.push(format!("{} uses `use super::*` — import explicitly (F4)", s.rel));
        }
        for layer in ["adapters", "emit"] {
            for at in path_uses(&s.masked, layer) {
                violations.push(format!(
                    "{}:{} names `{layer}::` — ports never reach the presentation/handler layer (§2.2)",
                    s.rel,
                    line_of(&s.masked, at)
                ));
            }
        }
    }
    let guidance = src(GUIDANCE);
    for helper in GUIDANCE_HELPERS {
        if !guidance.is_some_and(|g| !declaration_offsets(&g.masked, helper).is_empty()) {
            violations.push(format!("{GUIDANCE} does not declare `{helper}`"));
        }
        for rel in ["src/cli/adapters.rs", CLI_MOD] {
            if let Some(s) = src(rel) {
                for at in declaration_offsets(&s.masked, helper) {
                    violations.push(format!(
                        "{rel}:{} still declares `{helper}` — it moves to {GUIDANCE}",
                        line_of(&s.masked, at)
                    ));
                }
            }
        }
    }
    report("R4 ports import explicitly and never reach presentation", &violations);
}

// ───────────────────────────── R5 · legacy doctor ─────────────────────────────

#[test]
fn r5_unreachable_legacy_default_doctor_chain_is_excised() {
    // DEV-PLAN §3.1 proof, X1/X2/X4/X5, F5.
    let mut violations = Vec::new();
    let names = X1_X2_DIAGNOSE_PORT_ITEMS
        .iter()
        .chain(X4_ADAPTERS_ITEMS)
        .chain(X5_DIAGNOSE_ITEMS);
    let cli = src_under("src/cli/");
    for name in names {
        for s in &cli {
            for at in declaration_offsets(&s.masked, name) {
                violations.push(format!("{}:{} still declares `{name}`", s.rel, line_of(&s.masked, at)));
            }
        }
    }
    // `doctor` is generic: only the diagnose port (inline at baseline) is checked.
    for rel in [CLI_MOD, DIAGNOSE_PORT] {
        if let Some(s) = src(rel) {
            for at in declaration_offsets(&s.masked, "doctor") {
                violations.push(format!("{rel}:{} still declares the legacy `fn doctor` (X1)", line_of(&s.masked, at)));
            }
        }
    }
    for s in src_under("src/") {
        for at in word_offsets(&s.masked, "diagnose_port") {
            let rest = s.masked[at + "diagnose_port".len()..].trim_start();
            let calls_doctor = rest
                .strip_prefix("::")
                .map(str::trim_start)
                .and_then(|r| r.strip_prefix("doctor"))
                .is_some_and(|r| !r.starts_with(is_ident));
            if calls_doctor {
                violations.push(format!(
                    "{}:{} references `diagnose_port::doctor` (X1)",
                    s.rel,
                    line_of(&s.masked, at)
                ));
            }
        }
    }
    match src("src/cli/diagnose.rs") {
        None => violations.push("src/cli/diagnose.rs must remain a file (C1, keeps wait_readiness)".into()),
        Some(s) if s.lines > 200 => violations.push(format!("src/cli/diagnose.rs has {} lines > 200", s.lines)),
        Some(_) => {}
    }
    let adapters = src("src/cli/adapters.rs").expect("src/cli/adapters.rs must remain (C1)");
    match fn_range(&adapters.masked, "cmd_doctor") {
        None => violations.push("src/cli/adapters.rs no longer declares `cmd_doctor`".into()),
        Some((start, end)) => {
            for at in word_offsets(&adapters.masked[start..=end], "default_report") {
                violations.push(format!(
                    "src/cli/adapters.rs:{} cmd_doctor still carries `default_report` (always false, §3.1)",
                    line_of(&adapters.masked, start + at)
                ));
            }
        }
    }
    if let Some(params) = fn_param_count(&adapters.masked, "finalize_doctor_report") {
        if params != 1 {
            violations.push(format!(
                "src/cli/adapters.rs `finalize_doctor_report` takes {params} parameters; the dead `default_report` branch goes (X4)"
            ));
        }
    }
    report("R5 unreachable legacy default-doctor chain is excised", &violations);
}

// ───────────────────────────── R6 · test shims ─────────────────────────────

#[test]
fn r6_diagnose_port_test_only_shims_are_gone() {
    // DEV-PLAN X3: test-only wrappers inside a production module.
    let mut violations = Vec::new();
    for s in src_under("src/cli/").into_iter().filter(|s| !is_test_file(&s.rel)) {
        for name in X3_TEST_SHIMS {
            for at in declaration_offsets(&s.masked, name) {
                violations.push(format!(
                    "{}:{} declares test shim `{name}` — tests call crate::diagnose::* directly",
                    s.rel,
                    line_of(&s.masked, at)
                ));
            }
        }
    }
    report("R6 diagnose_port test-only shims are gone", &violations);
}

// ───────────────────────────── R7 · dispatch ─────────────────────────────

#[test]
fn r7_prepared_dispatch_is_typed_and_exhaustive() {
    // DEV-PLAN §3.3 / X9 / F7 / C8.
    let mut violations = Vec::new();
    let emit = src("src/cli/emit.rs").expect("src/cli/emit.rs must remain (C1)");
    match fn_range(&emit.masked, "dispatch_prepared") {
        None => violations.push("src/cli/emit.rs no longer declares `dispatch_prepared`".into()),
        Some((start, end)) => {
            let code = &emit.production[start..=end];
            for dead in ["\"add-agent\"", "\"start-agent\""] {
                for (at, _) in code.match_indices(dead) {
                    violations.push(format!(
                        "src/cli/emit.rs:{} dispatch_prepared still names {dead} (intent::run always intercepts it, X9)",
                        line_of(&emit.production, start + at)
                    ));
                }
            }
            for at in wildcard_arms(&emit.masked[start..=end]) {
                violations.push(format!(
                    "src/cli/emit.rs:{} dispatch_prepared has a `_ =>` arm — match PreparedCommand exhaustively (F7)",
                    line_of(&emit.masked, start + at)
                ));
            }
        }
    }
    if let Some((start, end)) = fn_range(&emit.masked, "dispatch_machine") {
        for at in wildcard_arms(&emit.masked[start..=end]) {
            violations.push(format!(
                "src/cli/emit.rs:{} dispatch_machine has a `_ =>` arm (F7)",
                line_of(&emit.masked, start + at)
            ));
        }
    }
    for (offset, line) in emit.raw.lines().enumerate().filter(|(_, l)| l.contains("cmd_attach_leader")) {
        violations.push(format!(
            "src/cli/emit.rs:{} still mentions retired `cmd_attach_leader`: {}",
            offset + 1,
            line.trim()
        ));
    }
    if word_offsets(&emit.production_masked, "DispatchKind").is_empty() {
        violations.push(
            "src/cli/emit.rs production code never matches `DispatchKind` — the catalog payload must drive prepared dispatch (§3.3)"
                .into(),
        );
    }
    let prepared_declared = src_under("src/cli/")
        .into_iter()
        .any(|s| !declaration_offsets(&s.production_masked, "PreparedCommand").is_empty());
    if !prepared_declared {
        violations.push("no production `enum PreparedCommand` under src/cli/ (§3.3)".into());
    }
    // Positive control (C8, sweep254): retired arms stay in `fn dispatch` before the
    // passthrough grammar constant.
    let retired = fn_range(&emit.masked, "dispatch");
    let passthrough = declaration_offsets(&emit.masked, "LEADER_PASSTHROUGH_COMMANDS").into_iter().next();
    match (retired, passthrough) {
        (Some((start, end)), Some(constant)) => {
            // Built from parts: this pure source scan must not itself carry the
            // retired-verb literals that the R6 hermetic static guard treats as CLI signals.
            let arm = format!("\"{}-leader\" | \"{}over\"", "attach", "take");
            if !emit.production[start..=end].contains(&arm) {
                violations.push(format!("`fn dispatch` lost its `{arm}` retirement arm (C8)"));
            }
            if start > constant {
                violations.push("`fn dispatch` must stay before `const LEADER_PASSTHROUGH_COMMANDS` (C8)".into());
            }
        }
        _ => violations.push("emit.rs must keep `fn dispatch` and `const LEADER_PASSTHROUGH_COMMANDS` (C8)".into()),
    }
    report("R7 prepared dispatch is typed and exhaustive", &violations);
}

// ───────────────────────────── R8 · catalog metadata ─────────────────────────────

#[test]
fn r8_command_catalog_carries_no_dead_metadata() {
    // DEV-PLAN X8 / P5.
    let mut violations = Vec::new();
    let spec = src("src/cli/spec.rs").expect("src/cli/spec.rs must remain (C1)");
    for (at, lint) in suppressed_lints(&spec.production, &["dead_code"]) {
        violations.push(format!("src/cli/spec.rs:{} suppresses `{lint}`", line_of(&spec.production, at)));
    }
    for field in ["category", "token_usage", "governance"] {
        let uses: Vec<usize> = word_offsets(&spec.masked, field)
            .into_iter()
            .filter(|at| {
                let rest = spec.masked[at + field.len()..].trim_start();
                rest.starts_with(':') && !rest.starts_with("::")
            })
            .collect();
        if !uses.is_empty() {
            violations.push(format!(
                "src/cli/spec.rs still has {} `{field}:` field occurrence(s), first at line {}",
                uses.len(),
                line_of(&spec.masked, uses[0])
            ));
        }
    }
    for item in ["CommandCategory", "TokenUsage", "GovernanceNote"] {
        for at in declaration_offsets(&spec.masked, item) {
            violations.push(format!("src/cli/spec.rs:{} still declares `{item}`", line_of(&spec.masked, at)));
        }
    }
    report("R8 command catalog carries no dead metadata", &violations);
}

// ───────────────────────────── R9 · stale scaffold docs ─────────────────────────────

#[test]
fn r9_cli_root_and_ports_carry_no_stale_scaffold_docs() {
    // DEV-PLAN X6: the "all fn bodies = unimplemented!" header, ROUND-0 and
    // PLACEHOLDER / CROSS-LANE banners describe code that no longer exists.
    let mut violations = Vec::new();
    let mut files: Vec<&'static Src> = vec![src(CLI_MOD).expect("src/cli/mod.rs must remain (C1)")];
    files.extend(port_production_files());
    for s in files {
        for (offset, line) in s.raw.lines().enumerate() {
            for marker in STALE_SCAFFOLD_MARKERS {
                if line.contains(marker) {
                    violations.push(format!("{}:{} carries stale `{marker}`: {}", s.rel, offset + 1, line.trim()));
                }
            }
        }
    }
    report("R9 cli root and ports carry no stale scaffold docs", &violations);
}

// ───────────────────────────── scanner self-checks ─────────────────────────────

#[test]
fn scanner_helpers_classify_their_inputs() {
    let masked = scrub("fn a(x: u8, y: Vec<(u8, u8)>) {}\nfn b(r: &mut V) {}\nfn c() {}", false);
    assert_eq!(fn_param_count(&masked, "a"), Some(2));
    assert_eq!(fn_param_count(&masked, "b"), Some(1));
    assert_eq!(fn_param_count(&masked, "c"), Some(0));
    assert_eq!(fn_param_count(&masked, "zzz"), None);
    let arms = scrub("match k { A => 1, Some(_) => 2, foo_ => 3, _ => 4 }", false);
    assert_eq!(wildcard_arms(&arms).len(), 1);
    let code = scrub("#![allow(\n    dead_code,\n    clippy::x\n)]\n#[allow(clippy::y)]\nlet v = x.expect(\"dead_code\");", true);
    let hits = suppressed_lints(&code, &["dead_code"]);
    assert_eq!(hits.len(), 1, "{hits:?}");
    let paths = scrub("use super::adapters::shell_quote; let emit = 1; emit(); crate::cli::emit :: x", false);
    assert_eq!(path_uses(&paths, "adapters").len(), 1);
    assert_eq!(path_uses(&paths, "emit").len(), 1);
}
