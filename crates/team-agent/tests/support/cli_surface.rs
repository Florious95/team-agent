//! Split-tolerant CLI source surfaces for source guards (T7 Slice 2, GM1–GM12).
//!
//! T7 Slice 2 moves the inline `cli/mod.rs` ports into file modules:
//! `src/cli/lifecycle_port.rs` + `src/cli/lifecycle_port/**`, `src/cli/diagnose_port.rs`
//! and `src/cli/leader_port.rs`. A guard that anchors a port must read the same
//! semantic surface before and after the move:
//!
//! - `port_surface(port)` is `src/cli/mod.rs` plus, when present, the port file and
//!   its sibling module dir (rel-path sorted, each part headed by `// @source:`).
//!   `src/cli/mod.rs` must exist, so the surface is never empty.
//! - `fn_body(surface, name)` returns the brace-matched item of the first `fn NAME`
//!   declaration. Comments and string/char literals are masked while matching, and
//!   the match is indentation-agnostic. It panics when the fn is missing, so a moved
//!   or renamed fn can never turn a guard vacuous.
//! - `compact(text)` drops all whitespace, so indentation-sensitive negative checks
//!   survive the one-level de-indent of the move.

#![allow(dead_code)]

use std::path::{Path, PathBuf};

fn crate_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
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

/// `(rel, text)` parts of `src/cli/mod.rs` plus the file-module port `port`
/// (`lifecycle_port`, `diagnose_port`, `leader_port`), when it exists.
pub fn port_parts(port: &str) -> Vec<(String, String)> {
    let root = crate_root();
    let read = |path: &Path| {
        std::fs::read_to_string(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
    };
    let mut parts = vec![("src/cli/mod.rs".to_string(), read(&root.join("src/cli/mod.rs")))];
    let mut files = Vec::new();
    let file = root.join(format!("src/cli/{port}.rs"));
    if file.is_file() {
        files.push(file);
    }
    rust_files(&root.join(format!("src/cli/{port}")), &mut files);
    files.sort();
    for path in files {
        let rel = path
            .strip_prefix(&root)
            .expect("part under crate root")
            .to_string_lossy()
            .replace('\\', "/");
        let text = read(&path);
        parts.push((rel, text));
    }
    parts
}

/// The port surface as one deterministic string.
pub fn port_surface(port: &str) -> String {
    port_parts(port)
        .into_iter()
        .map(|(rel, text)| format!("// @source: {rel}\n{text}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Comments and string/char literals replaced by spaces. Byte length is
/// preserved (multi-byte chars become that many spaces), so offsets agree with
/// the input.
pub fn masked(source: &str) -> String {
    let chars: Vec<(usize, char)> = source.char_indices().collect();
    let mut out = source.as_bytes().to_vec();
    let mut blank = |from: usize, to: usize| {
        for b in &mut out[from..to] {
            if *b != b'\n' {
                *b = b' ';
            }
        }
    };
    let end_of = |k: usize| chars.get(k).map_or(source.len(), |(at, _)| *at);
    let mut i = 0;
    while i < chars.len() {
        let (at, c) = chars[i];
        let next = chars.get(i + 1).map(|(_, c)| *c);
        if c == '/' && next == Some('/') {
            let mut j = i;
            while j < chars.len() && chars[j].1 != '\n' {
                j += 1;
            }
            blank(at, end_of(j));
            i = j;
        } else if c == '/' && next == Some('*') {
            let mut depth = 0;
            let mut j = i;
            while j < chars.len() {
                if chars[j].1 == '/' && chars.get(j + 1).map(|(_, c)| *c) == Some('*') {
                    depth += 1;
                    j += 2;
                } else if chars[j].1 == '*' && chars.get(j + 1).map(|(_, c)| *c) == Some('/') {
                    depth -= 1;
                    j += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    j += 1;
                }
            }
            blank(at, end_of(j));
            i = j;
        } else if (c == 'r' || (c == 'b' && next == Some('r')))
            && !i
                .checked_sub(1)
                .is_some_and(|p| chars[p].1.is_alphanumeric() || chars[p].1 == '_')
            && {
                let mut j = if c == 'b' { i + 2 } else { i + 1 };
                while chars.get(j).map(|(_, c)| *c) == Some('#') {
                    j += 1;
                }
                chars.get(j).map(|(_, c)| *c) == Some('"')
            }
        {
            let mut j = if c == 'b' { i + 2 } else { i + 1 };
            let mut hashes = 0;
            while chars[j].1 == '#' {
                hashes += 1;
                j += 1;
            }
            j += 1;
            while j < chars.len() {
                if chars[j].1 == '"'
                    && (1..=hashes).all(|k| chars.get(j + k).map(|(_, c)| *c) == Some('#'))
                {
                    j += hashes + 1;
                    break;
                }
                j += 1;
            }
            blank(at, end_of(j));
            i = j;
        } else if c == '"' {
            let mut j = i + 1;
            while j < chars.len() {
                if chars[j].1 == '\\' {
                    j += 2;
                    continue;
                }
                if chars[j].1 == '"' {
                    j += 1;
                    break;
                }
                j += 1;
            }
            blank(at, end_of(j));
            i = j;
        } else if c == '\'' {
            let close = if next == Some('\\') {
                (i + 3..chars.len().min(i + 13)).find(|&j| chars[j].1 == '\'')
            } else if chars.get(i + 2).map(|(_, c)| *c) == Some('\'') {
                Some(i + 2)
            } else {
                None
            };
            match close {
                Some(end) => {
                    blank(at, end_of(end + 1));
                    i = end + 1;
                }
                None => i += 1,
            }
        } else {
            i += 1;
        }
    }
    String::from_utf8(out).expect("masking keeps UTF-8 boundaries")
}

fn is_ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// `(start, inclusive end)` of the first `fn NAME` item, matched on the masked view.
pub fn fn_range(text: &str, name: &str) -> Option<(usize, usize)> {
    let view = masked(text);
    let at = view.match_indices(name).map(|(at, _)| at).find(|at| {
        let before = view[..*at].trim_end();
        !view[..*at].chars().next_back().is_some_and(is_ident)
            && !view[at + name.len()..].chars().next().is_some_and(is_ident)
            && before.ends_with("fn")
            && !before[..before.len() - 2].chars().next_back().is_some_and(is_ident)
    })?;
    let open = at + view[at..].find('{')?;
    if view[at..open].contains(';') {
        return None;
    }
    let mut depth = 0usize;
    for (offset, c) in view[open..].char_indices() {
        match c {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return Some((at, open + offset));
                }
            }
            _ => {}
        }
    }
    None
}

/// Raw text of the first `fn NAME` item; panics when it is missing.
pub fn fn_body<'a>(text: &'a str, name: &str) -> &'a str {
    let (start, end) = fn_range(text, name)
        .unwrap_or_else(|| panic!("`fn {name}` is not declared in the guarded CLI surface"));
    &text[start..=end]
}

/// Concatenated raw bodies of every named fn; each must exist.
pub fn fn_bodies(text: &str, names: &[&str]) -> String {
    names
        .iter()
        .map(|name| fn_body(text, name))
        .collect::<Vec<_>>()
        .join("\n")
}

/// All whitespace removed.
pub fn compact(text: &str) -> String {
    text.chars().filter(|c| !c.is_whitespace()).collect()
}

/// The production fns that lay between `pub fn shutdown(` and
/// `pub fn shutdown_with_transport(` in the pre-split `cli/mod.rs` (L505–1528 @91e53a1).
pub const SHUTDOWN_ENTRY_FNS: &[&str] = &[
    "shutdown",
    "shutdown_descendants",
    "shutdown_selected",
    "anchor_sessions_from_state",
    "push_unique_session",
    "bare_shutdown_socket_cleanup",
    "state_generation",
    "state_for_session",
    "session_ownership",
    "state_uses_external_leader",
    "owned_shutdown_endpoint",
    "endpoint_matches_workspace_socket",
    "socket_file_for_endpoint",
    "cleanup_owned_empty_endpoint",
];
