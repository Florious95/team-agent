//! T6 Slice 2 — structural RED contract for the process read side, the single
//! signal executor, the shutdown reaper split and the legacy coordinator shrink.
//!
//! Spec: `.team/artifacts/t6-slice2/DEV-PLAN.md` §2.2 (naming contract), §2.3 (move
//! list), §3 (excision list X1–X20, fail-closed boundaries F1–F7) and §7.1 (R1–R6).
//! Pure source scan: no process, no tmux, no CLI. Every check collects all
//! violations first and prints them with `file:line` so the dev seat can act on
//! the log alone.
//!
//! Views used by the scans:
//! - *masked*: comments AND string/char literals blanked (identifier scans);
//! - *code*: comments blanked, string literals kept (literal scans);
//! - *production*: `code` minus test-only files and `#[cfg(test)]` items.
//!   All three views keep one ASCII byte per source char, so offsets agree.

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
        Self { lines: raw.lines().count(), rel, masked, production, production_masked }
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
        "\n[{rule}] {} violation(s) — see DEV-PLAN.md (t6-slice2):\n  - {}\n",
        violations.len(),
        violations.join("\n  - ")
    );
}

const MOVED_REAPER_NAMES: &[&str] = &[
    "ShutdownReapScope",
    "ShutdownProtection",
    "state_process_roots",
    "collect_agent_process_roots",
    "value_u32",
    "reap_process_tree",
    "sample_shutdown_processes",
    "probed_process_table",
    "shutdown_table_snapshot",
    "extend_protection_with_process_root",
    "protect_sibling_carriers",
    "protect_unverified_panes",
    "extend_protection_with_unowned_carriers",
    "shutdown_protection_set",
    "shutdown_pid_is_alive",
    "wait_for_processes_gone",
    "process_residuals",
    "matched_processes",
    "with_process_table_test_probe",
    "with_pid_liveness_test_probe",
];

const REAPER_FILES: &[&str] = &[
    "src/lifecycle/reaper/mod.rs",
    "src/lifecycle/reaper/protection.rs",
    "src/lifecycle/reaper/sample.rs",
];

// ───────────────────────────── R1 — one whole-table ps ─────────────────────────────

#[test]
fn r1_whole_table_ps_lives_only_in_process_table() {
    // DEV-PLAN F4 / I-9: whole-table ps queries ("-axo"/"-axww") are built only by
    // platform/process_table.rs (plus the T8-deferred cli/doctor_probe.rs).
    const ALLOWED: &[&str] = &["src/platform/process_table.rs", "src/cli/doctor_probe.rs"];
    let mut violations = Vec::new();
    for s in sources().iter().filter(|s| !s.production.is_empty()) {
        if ALLOWED.contains(&s.rel.as_str()) {
            continue;
        }
        for literal in ["\"-axo\"", "\"-axww\""] {
            for (at, _) in s.production.match_indices(literal) {
                violations.push(format!(
                    "{}:{} builds a whole-table ps query {literal}; use platform::process_table::ProcessTable::sample_query(TableQuery::{{Shutdown|Parents|Commands}})",
                    s.rel,
                    line_of(&s.production, at)
                ));
            }
        }
    }
    report("R1/F4 whole-table ps outside process_table.rs", &violations);
}

#[test]
fn r1_coordinator_keeps_only_the_pid_stat_probe() {
    // DEV-PLAN §2.4: pid_is_running keeps its `ps -p <pid> -o stat=`; it is the
    // only ps left in the legacy coordinator.
    let health = src("src/coordinator/health.rs").expect("src/coordinator/health.rs must exist (stage2 LIVE_NEIGHBOURS)");
    let sites: Vec<usize> = health.production.match_indices("Command::new(\"ps\")").map(|(at, _)| at).collect();
    let mut violations = Vec::new();
    if sites.len() != 1 {
        violations.push(format!(
            "src/coordinator/health.rs constructs {} ps commands at lines {:?}; exactly 1 (the pid_is_running `-o stat=` probe) may remain",
            sites.len(),
            sites.iter().map(|at| line_of(&health.production, *at)).collect::<Vec<_>>()
        ));
    }
    for at in &sites {
        let stmt_end = health.production[*at..].find(';').map(|e| at + e).unwrap_or(health.production.len());
        if !health.production[*at..stmt_end].contains("stat=") {
            violations.push(format!(
                "src/coordinator/health.rs:{} ps command is not the `-o stat=` liveness probe",
                line_of(&health.production, *at)
            ));
        }
    }
    report("R1 coordinator ps sites", &violations);
}

// ───────────────────────────── R2 — duplicate walkers / stubs gone ─────────────────────────────

#[test]
fn r2_duplicate_tree_walkers_and_ps_parsers_are_deleted() {
    // DEV-PLAN X6, X15, X16: one tree walk (process_tree_from_table + descendants_sorted).
    let mut violations = Vec::new();
    for name in ["process_tree_pids", "collect_child_pids", "ps_parent_map", "ps_command_rows"] {
        for s in sources() {
            for at in declaration_offsets(&s.masked, name) {
                violations.push(format!("{}:{} still declares `{name}`", s.rel, line_of(&s.masked, at)));
            }
        }
    }
    report("R2 duplicate tree walkers / ps parsers", &violations);
}

#[test]
fn r2_platform_process_drops_lying_stubs_and_unbounded_tree() {
    // DEV-PLAN X14/X15: `process_snapshot` (Ok(empty) placeholder), `ProcessInfo`,
    // platform `Pid` and the unbounded `process_tree` are excised.
    let process = src("src/platform/process.rs").expect("src/platform/process.rs must exist");
    let mut violations = Vec::new();
    for (name, kind) in [
        ("process_snapshot", "fn"),
        ("process_tree", "fn"),
        ("ProcessInfo", "struct"),
        ("Pid", "struct"),
    ] {
        for at in declaration_offsets(&process.masked, name) {
            violations.push(format!("src/platform/process.rs:{} still declares `{kind} {name}`", line_of(&process.masked, at)));
        }
    }
    report("R2 platform::process stubs", &violations);
}

#[test]
fn r2_platform_never_runs_an_unbounded_ps() {
    // DEV-PLAN F7 / D3: every ps under platform/ goes through
    // os_probe::bounded_command_output_with_probe; no `.output()` on a ps Command.
    let mut violations = Vec::new();
    for s in src_under("src/platform/").into_iter().filter(|s| !s.production.is_empty()) {
        for (at, _) in s.production.match_indices("Command::new(\"ps\")") {
            let stmt_end = s.production[at..].find(';').map(|e| at + e).unwrap_or(s.production.len());
            if s.production[at..stmt_end].contains(".output()") {
                violations.push(format!(
                    "{}:{} runs ps with an unbounded `.output()`; route it through os_probe::bounded_command_output_with_probe",
                    s.rel,
                    line_of(&s.production, at)
                ));
            }
        }
    }
    report("R2/F7 unbounded ps under platform/", &violations);
}

// ───────────────────────────── R3 — one signal executor ─────────────────────────────

fn call_sites(text: &str, name: &str) -> Vec<usize> {
    word_offsets(text, name)
        .into_iter()
        .filter(|at| text[at + name.len()..].trim_start().starts_with('('))
        .filter(|at| {
            let before = text[..*at].trim_end();
            !(before.ends_with("fn") && !before[..before.len() - 2].ends_with(is_ident))
        })
        .collect()
}

#[test]
fn r3_terminate_pid_is_called_only_by_the_reaper_executor() {
    // DEV-PLAN F2: platform::process::terminate_pid call sites are exactly
    // platform/reaper.rs and the #[cfg(windows)] shutdown_conpty_shim (deferred).
    let mut violations = Vec::new();
    for s in sources().iter().filter(|s| !s.production_masked.is_empty()) {
        if s.rel == "src/platform/reaper.rs" {
            continue;
        }
        let mut excluded = Vec::new();
        // T7 Slice 2 (GM15): the #[cfg(windows)] shim stop moves with the shutdown
        // port from inline cli/mod.rs to cli/lifecycle_port/.
        if s.rel == "src/cli/mod.rs" || s.rel.starts_with("src/cli/lifecycle_port") {
            for at in declaration_offsets(&s.production_masked, "shutdown_conpty_shim") {
                excluded.push((at, item_end(&s.production_masked, at)));
            }
        }
        for at in call_sites(&s.production_masked, "terminate_pid") {
            if excluded.iter().any(|(start, end)| *start <= at && at <= *end) {
                continue;
            }
            violations.push(format!(
                "{}:{} calls terminate_pid directly; signal through platform::reaper::terminate_pinned",
                s.rel,
                line_of(&s.production_masked, at)
            ));
        }
    }
    report("R3/F2 terminate_pid call sites", &violations);
}

#[test]
fn r3_reap_child_is_called_only_by_reaper_modules() {
    // DEV-PLAN F3.
    let mut violations = Vec::new();
    for s in sources().iter().filter(|s| !s.production_masked.is_empty()) {
        if s.rel == "src/platform/reaper.rs" || s.rel.starts_with("src/lifecycle/reaper/") {
            continue;
        }
        for at in call_sites(&s.production_masked, "reap_child_if_possible") {
            // The primitive's own definition module may forward between its cfg impls.
            if s.rel == "src/platform/process.rs" {
                continue;
            }
            violations.push(format!(
                "{}:{} calls reap_child_if_possible outside platform/reaper.rs / lifecycle/reaper/",
                s.rel,
                line_of(&s.production_masked, at)
            ));
        }
    }
    report("R3/F3 reap_child_if_possible call sites", &violations);
}

#[test]
fn r3_bare_pid_kill_backdoor_is_gone() {
    // DEV-PLAN X1/D1: no public bare-PID kill entry survives anywhere in src.
    let mut violations = Vec::new();
    for s in sources() {
        for at in word_offsets(&s.masked, "terminate_pid_tree") {
            violations.push(format!("{}:{} still names terminate_pid_tree", s.rel, line_of(&s.masked, at)));
        }
    }
    report("R3/X1 terminate_pid_tree", &violations);
}

#[test]
fn r3_reaper_executor_exists_and_escalates_term_before_kill() {
    // DEV-PLAN §2.2/§2.5: platform/reaper.rs declares terminate_pinned, which sends
    // TerminateGraceful before TerminateForce (Gap 37 escalation order).
    let Some(reaper) = src("src/platform/reaper.rs") else {
        report("R3 executor", &["src/platform/reaper.rs does not exist (DEV-PLAN §2.1)".to_string()]);
        return;
    };
    let mut violations = Vec::new();
    for name in ["terminate_pinned", "pin"] {
        if declaration_offsets(&reaper.masked, name).is_empty() {
            violations.push(format!("src/platform/reaper.rs does not declare `fn {name}`"));
        }
    }
    for name in ["PinnedTarget", "StopPolicy", "ReapHooks", "ReapReport"] {
        if declaration_offsets(&reaper.masked, name).is_empty() {
            violations.push(format!("src/platform/reaper.rs does not declare `{name}`"));
        }
    }
    if let Some(body) = fn_body(&reaper.masked, "terminate_pinned") {
        match (body.find("TerminateGraceful"), body.find("TerminateForce")) {
            (Some(term), Some(kill)) if term < kill => {}
            (term, kill) => violations.push(format!(
                "fn terminate_pinned must send SignalKind::TerminateGraceful before SignalKind::TerminateForce (term={term:?}, kill={kill:?})"
            )),
        }
    }
    if reaper.lines > 300 {
        violations.push(format!("src/platform/reaper.rs has {} lines > 300", reaper.lines));
    }
    report("R3 executor", &violations);
}

// ───────────────────────────── R4 — one ownership predicate, one audit writer ─────────────────────────────

#[test]
fn r4_duplicate_ownership_predicates_and_dead_spawn_cwd_plumbing_are_deleted() {
    // DEV-PLAN X4, X17.
    let mut violations = Vec::new();
    for name in [
        "coordinator_pid_owned_by_path",
        "coordinator_pid_owned_by_workspace",
        "process_matches_workspace",
        "state_spawn_cwds",
        "collect_spawn_cwds",
        "_spawn_cwds",
        "is_team_agent_binary",
    ] {
        for s in sources() {
            for at in word_offsets(&s.masked, name) {
                violations.push(format!("{}:{} still names `{name}`", s.rel, line_of(&s.masked, at)));
            }
        }
    }
    report("R4 duplicate predicates", &violations);
}

#[test]
fn r4_shared_predicates_and_signal_audit_are_declared() {
    // DEV-PLAN §2.2 naming contract.
    let mut violations = Vec::new();
    for (file, name) in [
        ("src/platform/argv.rs", "argv_names_workspace"),
        ("src/platform/argv.rs", "is_team_agent_argv0"),
        ("src/kill_audit.rs", "pre_signal_audit"),
        ("src/platform/process_table.rs", "TableQuery"),
        ("src/platform/process_table.rs", "sample_query"),
        ("src/platform/process_table.rs", "descendants_sorted"),
    ] {
        match src(file) {
            Some(s) if !declaration_offsets(&s.masked, name).is_empty() => {}
            Some(_) => violations.push(format!("{file} does not declare `{name}`")),
            None => violations.push(format!("{file} does not exist")),
        }
    }
    if let Some(table) = src("src/platform/process_table.rs") {
        if let Some(at) = declaration_offsets(&table.masked, "TableQuery").first() {
            let body = &table.masked[*at..=item_end(&table.masked, *at)];
            for variant in ["Shutdown", "Parents", "Commands"] {
                if word_offsets(body, variant).is_empty() {
                    violations.push(format!("enum TableQuery lacks variant `{variant}`"));
                }
            }
        }
    }
    report("R4 naming contract", &violations);
}

#[test]
fn r4_pid_signal_audit_payload_is_written_only_by_kill_audit() {
    // DEV-PLAN X19: the inline `"signal-pid"` audit JSON moves into kill_audit::pre_signal_audit.
    let mut violations = Vec::new();
    for s in sources().iter().filter(|s| !s.production.is_empty() && s.rel != "src/kill_audit.rs") {
        for (at, _) in s.production.match_indices("\"signal-pid\"") {
            violations.push(format!(
                "{}:{} writes the PID-signal audit payload inline; call kill_audit::pre_signal_audit",
                s.rel,
                line_of(&s.production, at)
            ));
        }
    }
    report("R4 inline signal audit", &violations);
}

// ───────────────────────────── R5 — physical split ─────────────────────────────

#[test]
fn r5_shutdown_reaper_files_exist_lint_clean_and_bounded() {
    let mut violations = Vec::new();
    for file in REAPER_FILES {
        match src(file) {
            None => violations.push(format!("{file} does not exist (DEV-PLAN §2.1)")),
            Some(s) if s.lines > 500 => violations.push(format!("{file} has {} lines > 500", s.lines)),
            Some(_) => {}
        }
    }
    if let Some(module) = src("src/lifecycle/reaper/mod.rs") {
        let lint_clean = module.masked.match_indices("#![deny(").any(|(at, _)| {
            let end = module.masked[at..].find(']').map(|e| at + e).unwrap_or(module.masked.len());
            let attr = &module.masked[at..end];
            attr.contains("dead_code") && attr.contains("unused_imports")
        });
        if !lint_clean {
            violations.push("src/lifecycle/reaper/mod.rs must carry #![deny(dead_code, unused_imports)] (overrides the lifecycle umbrella allow)".to_string());
        }
    }
    if let Some(lifecycle) = src("src/lifecycle/mod.rs") {
        if word_offsets(&lifecycle.masked, "reaper").is_empty() {
            violations.push("src/lifecycle/mod.rs does not declare `mod reaper`".to_string());
        }
    }
    report("R5 reaper module files", &violations);
}

#[test]
fn r5_process_reaper_cluster_left_cli_mod() {
    // DEV-PLAN §2.3: the 20 process-only names are declared under lifecycle/reaper/
    // and no longer in cli/mod.rs; cli/mod.rs shrinks to ≤ 6,150 lines.
    let cli = src("src/cli/mod.rs").expect("src/cli/mod.rs");
    let reaper: Vec<&Src> = REAPER_FILES.iter().filter_map(|f| src(f)).collect();
    let mut violations = Vec::new();
    for name in MOVED_REAPER_NAMES {
        for at in declaration_offsets(&cli.masked, name) {
            violations.push(format!("src/cli/mod.rs:{} still declares `{name}`", line_of(&cli.masked, at)));
        }
        if !reaper.iter().any(|s| !declaration_offsets(&s.masked, name).is_empty()) {
            violations.push(format!("`{name}` is not declared under src/lifecycle/reaper/"));
        }
    }
    if cli.lines > 6150 {
        violations.push(format!("src/cli/mod.rs has {} lines > 6150", cli.lines));
    }
    report("R5 move list", &violations);
}

#[test]
fn r5_new_t6_modules_do_not_depend_on_cli_or_coordinator() {
    // DEV-PLAN F6: dependency direction cli/coordinator/diagnose → reaper/platform.
    let mut files: Vec<&str> = REAPER_FILES.to_vec();
    files.extend(["src/platform/reaper.rs", "src/platform/process_table.rs", "src/platform/argv.rs"]);
    let mut violations = Vec::new();
    for file in files {
        let Some(s) = src(file) else {
            violations.push(format!("{file} does not exist, so the dependency direction cannot be verified"));
            continue;
        };
        for needle in ["crate::cli", "crate::coordinator", "super::super::cli", "super::super::coordinator"] {
            for (at, _) in s.production_masked.match_indices(needle) {
                violations.push(format!("{file}:{} references `{needle}`", line_of(&s.production_masked, at)));
            }
        }
    }
    report("R5/F6 reverse dependency", &violations);
}

// ───────────────────────────── R6 — legacy coordinator shrink ─────────────────────────────

#[test]
fn r6_coordinator_module_root_is_lint_clean_and_enumerated() {
    let module = src("src/coordinator/mod.rs").expect("src/coordinator/mod.rs");
    let mut violations = Vec::new();
    for lint in ["dead_code", "unused_imports"] {
        for (at, _) in module.masked.match_indices("allow(") {
            let end = module.masked[at..].find(')').map(|e| at + e).unwrap_or(module.masked.len());
            if module.masked[at..end].contains(lint) {
                violations.push(format!("src/coordinator/mod.rs:{} still allows {lint}", line_of(&module.masked, at)));
            }
        }
    }
    for (at, _) in module.masked.match_indices("::*") {
        let line_start = module.masked[..at].rfind('\n').map(|p| p + 1).unwrap_or(0);
        if module.masked[line_start..at].trim_start().starts_with("pub use") {
            violations.push(format!(
                "src/coordinator/mod.rs:{} re-exports with a glob; enumerate the public surface (DEV-PLAN §2.4)",
                line_of(&module.masked, at)
            ));
        }
    }
    for name in ["Provider", "ProviderAdapter", "Value"] {
        for at in word_offsets(&module.production_masked, name) {
            violations.push(format!("src/coordinator/mod.rs:{} keeps the unused import `{name}`", line_of(&module.masked, at)));
        }
    }
    report("R6 coordinator/mod.rs", &violations);
}

#[test]
fn r6_coordinator_types_drop_dead_items() {
    let types = src("src/coordinator/types.rs").expect("src/coordinator/types.rs");
    let mut violations = Vec::new();
    for name in ["SchemaError", "EventLog", "CmdlineUnparsed", "AgentId", "ProviderAdapter", "RolloutPath", "Provider"] {
        for at in word_offsets(&types.masked, name) {
            violations.push(format!("src/coordinator/types.rs:{} still names `{name}` (DEV-PLAN X10/X11/X12/X13)", line_of(&types.masked, at)));
        }
    }
    if types.lines > 300 {
        violations.push(format!("src/coordinator/types.rs has {} lines > 300", types.lines));
    }
    for s in sources() {
        for at in word_offsets(&s.masked, "CmdlineUnparsed") {
            if s.rel != "src/coordinator/types.rs" {
                violations.push(format!("{}:{} still names `CmdlineUnparsed`", s.rel, line_of(&s.masked, at)));
            }
        }
        for at in word_offsets(&s.masked, "include_unparsed") {
            violations.push(format!("{}:{} keeps the dead `include_unparsed` branch", s.rel, line_of(&s.masked, at)));
        }
    }
    report("R6 coordinator/types.rs", &violations);
}

#[test]
fn r6_coordinator_health_is_split_and_bounded() {
    let mut violations = Vec::new();
    let health = src("src/coordinator/health.rs").expect("src/coordinator/health.rs");
    if health.lines > 500 {
        violations.push(format!("src/coordinator/health.rs has {} lines > 500", health.lines));
    }
    let raw = std::fs::read_to_string(crate_root().join("src/coordinator/health.rs")).unwrap();
    for stale in ["start_coordinator", "coordinator_log_path"] {
        for (at, _) in raw.match_indices(stale) {
            violations.push(format!(
                "src/coordinator/health.rs:{} still mentions the non-existent `{stale}`",
                raw[..at].matches('\n').count() + 1
            ));
        }
    }
    if !declaration_offsets(&health.masked, "message_store_schema_health").is_empty() {
        violations.push("src/coordinator/health.rs still declares `fn message_store_schema_health` (DEV-PLAN X9)".to_string());
    }
    match src("src/coordinator/metadata.rs") {
        None => violations.push("src/coordinator/metadata.rs does not exist (DEV-PLAN §2.4)".to_string()),
        Some(meta) => {
            if meta.lines > 300 {
                violations.push(format!("src/coordinator/metadata.rs has {} lines > 300", meta.lines));
            }
            for name in ["coordinator_binary_identity_relation", "current_coordinator_binary_identity", "read_coordinator_metadata"] {
                if declaration_offsets(&meta.masked, name).is_empty() {
                    violations.push(format!("src/coordinator/metadata.rs does not declare `{name}`"));
                }
            }
        }
    }
    // Pinned in place by stage2 LIVE_NEIGHBOURS and the stage3 reach baseline.
    for name in [
        "retire_legacy_coordinator",
        "retire_legacy_coordinator_for_status",
        "legacy_coordinator_value",
        "stop_coordinator",
        "write_coordinator_metadata",
        "pid_is_running",
    ] {
        if declaration_offsets(&health.masked, name).is_empty() {
            violations.push(format!("src/coordinator/health.rs must keep declaring `{name}`"));
        }
    }
    report("R6 coordinator/health.rs", &violations);
}

#[test]
fn r6_platform_process_and_misc_residue() {
    let mut violations = Vec::new();
    let process = src("src/platform/process.rs").expect("src/platform/process.rs");
    if process.lines > 450 {
        violations.push(format!("src/platform/process.rs has {} lines > 450", process.lines));
    }
    for s in sources() {
        if let Some(at) = declaration_offsets(&s.masked, "CoordinatorStopObservation").first() {
            let body = &s.masked[*at..=item_end(&s.masked, *at)];
            if !word_offsets(body, "Unknown").is_empty() {
                violations.push(format!(
                    "{}:{} CoordinatorStopObservation still has the never-constructed `Unknown` variant (DEV-PLAN X18)",
                    s.rel,
                    line_of(&s.masked, *at)
                ));
            }
        }
    }
    let os_probe = std::fs::read_to_string(crate_root().join("src/os_probe.rs")).unwrap();
    if os_probe.contains("pane_foreground_and_root_pgrp") {
        violations.push("src/os_probe.rs still advertises the retired `pane_foreground_and_root_pgrp` (DEV-PLAN X20)".to_string());
    }
    report("R6 residue", &violations);
}

// ───────────────────────────── helper self-check (GREEN → GREEN) ─────────────────────────────

#[test]
fn guard_scan_helpers_ignore_comments_literals_and_cfg_test() {
    let sample = "// fn ghost() {}\nconst S: &str = \"fn fake() { terminate_pid( }\";\n/* struct Hidden; */\n\
                  fn real() { terminate_pid(1); }\n#[cfg(test)]\nmod tests { fn only_test() { terminate_pid(2); } }\n\
                  fn café() {}\n";
    let masked = scrub(sample, false);
    let code = scrub(sample, true);
    assert_eq!(masked.len(), code.len());
    assert!(declaration_offsets(&masked, "ghost").is_empty());
    assert!(declaration_offsets(&masked, "fake").is_empty());
    assert!(declaration_offsets(&masked, "Hidden").is_empty());
    assert_eq!(declaration_offsets(&masked, "real").len(), 1);
    assert!(code.contains("\"fn fake() { terminate_pid( }\""));
    let production = blank_ranges(&masked, &cfg_test_regions(&masked));
    assert_eq!(call_sites(&production, "terminate_pid").len(), 1, "{production}");
    assert_eq!(call_sites(&masked, "terminate_pid").len(), 2);
    assert!(fn_body(&masked, "real").is_some_and(|body| body.contains("terminate_pid(1)")));
    assert!(is_test_file("src/cli/intent/runtime_tests.rs") && !is_test_file("src/cli/mod.rs"));
}
