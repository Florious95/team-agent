//! Shared composite source reader for source-guard contracts (verifier-frozen).
//!
//! A guard that anchors a semantic surface (send funnel / launch spawn /
//! status projection) must survive a mechanical file split: the guarded
//! pattern may live in `src/cli/send.rs` OR any module file under the
//! sibling dir `src/cli/send/`. This helper reads BOTH, deterministically
//! (rel-path sorted, each part prefixed with a `// @source:` header), and
//! panics loudly when neither exists - a missing surface must never read as
//! an empty (trivially green) source.

#![allow(dead_code)]

use std::path::Path;

/// All `.rs` parts of the composite surface for `rel` (e.g.
/// `src/cli/send.rs`): the file itself if present, plus every `.rs` file
/// under the sibling module dir (`src/cli/send/`), recursively, sorted by
/// rel path.
pub fn composite_files(rel: &str) -> Vec<(String, String)> {
    composite_files_at(Path::new(env!("CARGO_MANIFEST_DIR")), rel)
}

pub(super) fn composite_files_at(root: &Path, rel: &str) -> Vec<(String, String)> {
    let mut parts = Vec::new();
    let file = root.join(rel);
    if file.is_file() {
        let text =
            std::fs::read_to_string(&file).unwrap_or_else(|error| panic!("read {rel}: {error}"));
        parts.push((rel.to_string(), text));
    }
    let sibling = rel
        .strip_suffix(".rs")
        .map(|stem| root.join(stem))
        .filter(|dir| dir.is_dir());
    if let Some(dir) = sibling {
        let mut stack = vec![dir];
        while let Some(current) = stack.pop() {
            for entry in std::fs::read_dir(&current)
                .unwrap_or_else(|error| panic!("read dir {}: {error}", current.display()))
            {
                let path = entry.expect("dir entry").path();
                if path.is_dir() {
                    stack.push(path);
                } else if path.extension().is_some_and(|ext| ext == "rs") {
                    let rel_part = path
                        .strip_prefix(root)
                        .expect("part under crate root")
                        .to_string_lossy()
                        .replace('\\', "/");
                    let text = std::fs::read_to_string(&path)
                        .unwrap_or_else(|error| panic!("read {rel_part}: {error}"));
                    parts.push((rel_part, text));
                }
            }
        }
    }
    assert!(
        !parts.is_empty(),
        "composite source surface is missing entirely: {rel} (no file, no sibling module dir) - \
         a guard must never run against an empty surface"
    );
    parts.sort_by(|a, b| a.0.cmp(&b.0));
    parts
}

/// The composite surface as one deterministic string.
pub fn composite_source(rel: &str) -> String {
    composite_files(rel)
        .into_iter()
        .map(|(part_rel, text)| format!("// @source: {part_rel}\n{text}"))
        .collect::<Vec<_>>()
        .join("\n")
}
