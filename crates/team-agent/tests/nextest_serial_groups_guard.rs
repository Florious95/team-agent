//! Guard for `.config/nextest.toml`. nextest runs each test in its own process,
//! so an in-process `#[serial(key)]` (other than `env`) or a static mutex that
//! serializes an integration binary's tests no longer serializes anything.
//! Every such site must be mapped to a `max-threads = 1` group or to the
//! exclusive tier. Copies of each tier's filter must agree, and the wait
//! tier must not overlap any serialized binary.

use regex::Regex;
use std::path::{Path, PathBuf};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().unwrap()
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

/// Keys of every serial_test attribute in `source` except the `env` key.
fn non_env_serial_keys(source: &str) -> Vec<String> {
    let mut keys = Vec::new();
    for line in source.lines().map(str::trim) {
        let Some(rest) = line.strip_prefix("#[serial_test::serial").or_else(|| line.strip_prefix("#[serial")) else {
            continue;
        };
        match rest.strip_prefix('(').and_then(|args| args.split(')').next()) {
            Some(args) => keys.extend(args.split(',').map(str::trim).filter(|key| *key != "env").map(String::from)),
            None if rest.starts_with(']') => keys.push("<bare>".into()),
            None => {}
        }
    }
    keys
}

/// The nextest filter token that must cover tests defined in `path`.
fn covering_token(crate_root: &Path, path: &Path) -> String {
    let relative = path.strip_prefix(crate_root).unwrap();
    let mut parts: Vec<String> = relative.iter().map(|part| part.to_string_lossy().into_owned()).collect();
    if parts[0] == "src" {
        let file = parts.pop().unwrap();
        let stem = file.trim_end_matches(".rs");
        if stem != "mod" {
            parts.push(stem.to_string());
        }
        format!("test(/^{}::/)", parts[1..].join("::"))
    } else {
        assert_eq!(parts.len(), 2, "serialized test outside a top-level integration target: {}", relative.display());
        format!("binary(={})", parts[1].trim_end_matches(".rs"))
    }
}

fn top_level_groups(value: &str) -> Vec<String> {
    let mut groups = Vec::new();
    let mut depth = 0;
    let mut start = 0;
    for (i, ch) in value.char_indices() {
        match ch {
            '(' => {
                if depth == 0 {
                    start = i + 1;
                }
                depth += 1;
            }
            ')' => {
                assert!(depth > 0, "unbalanced filter: {value}");
                depth -= 1;
                if depth == 0 {
                    groups.push(value[start..i].to_owned());
                }
            }
            _ => {}
        }
    }
    assert_eq!(depth, 0, "unbalanced filter: {value}");
    groups
}

fn quoted_value(line: &str) -> &str {
    line.split(['\'', '"']).nth(1).unwrap()
}

fn set_copies(config: &str, marker: &str, group: usize) -> Vec<String> {
    let lines: Vec<_> = config.lines().map(str::trim).collect();
    lines
        .iter()
        .enumerate()
        .filter(|(_, line)| line.contains(marker))
        .map(|(index, _)| {
            let line = lines[index + 1..].iter().find(|line| !line.is_empty() && !line.starts_with('#')).unwrap();
            let value = quoted_value(line);
            if value.starts_with("not (") {
                top_level_groups(value).remove(group)
            } else {
                value.to_owned()
            }
        })
        .collect()
}

fn exclusive_copies(config: &str) -> Vec<String> {
    set_copies(config, "EXCLUSIVE-SET (copy", 0)
}

fn wait_copies(config: &str) -> Vec<String> {
    set_copies(config, "WAIT-SET (copy", 1)
}

fn serial_filters(config: &str) -> Vec<&str> {
    let serial = Regex::new(r"(?m)^\s*([\w-]+)\s*=\s*\{[^}\n]*\bmax-threads\s*=\s*1\b").unwrap();
    let groups: Vec<_> = serial.captures_iter(config).map(|c| c.get(1).unwrap().as_str()).collect();
    config
        .split("[[profile.")
        .skip(1)
        .filter_map(|block| {
            let field = |key: &str| {
                block
                    .lines()
                    .filter_map(|line| line.split_once('='))
                    .find_map(|(k, v)| (k.trim() == key).then(|| quoted_value(v)))
            };
            let group = field("test-group")?;
            groups.contains(&group).then(|| field("filter").unwrap())
        })
        .collect()
}

#[test]
fn every_cross_process_serialization_need_is_mapped_in_nextest_config() {
    let root = repo_root();
    let config = std::fs::read_to_string(root.join(".config/nextest.toml")).unwrap();
    let crate_root = root.join("crates/team-agent");
    let mut files = Vec::new();
    rust_files(&crate_root.join("src"), &mut files);
    rust_files(&crate_root.join("tests"), &mut files);
    files.sort();

    let mut unmapped = Vec::new();
    let mut mapped = 0;
    for path in &files {
        let source = std::fs::read_to_string(path).unwrap();
        let keys = non_env_serial_keys(&source);
        let static_mutex = path.parent() == Some(crate_root.join("tests").as_path())
            && source.lines().any(|line| line.starts_with("static ") && line.contains("Mutex<()>"));
        if keys.is_empty() && !static_mutex {
            continue;
        }
        let token = covering_token(&crate_root, path);
        if config.contains(&token) {
            mapped += 1;
        } else {
            unmapped.push(format!("{} keys={keys:?} static_mutex={static_mutex} needs {token}", path.display()));
        }
    }

    let exclusive = exclusive_copies(&config);
    let wait = wait_copies(&config);
    assert!(
        unmapped.is_empty()
            && mapped > 0
            && exclusive.len() == 3
            && exclusive.iter().all(|copy| copy == &exclusive[0])
            && wait.len() == 2
            && wait[0] == wait[1],
        "nextest config must serialize every in-process serial key and static-mutex binary across processes, \
         and keep three identical exclusive-set copies and two identical wait-set copies; \
         mapped={mapped}; unmapped={unmapped:#?}; exclusive={exclusive:#?}; wait={wait:#?}"
    );

    let serial = serial_filters(&config);
    for token in Regex::new(r"binary\(=[^)]+\)").unwrap().find_iter(&wait[0]) {
        let token = token.as_str();
        assert!(
            !exclusive[0].contains(token) && !serial.iter().any(|filter| filter.contains(token)),
            "wait-set binary {token} must not be exclusive or in a max-threads = 1 group"
        );
    }
}

/// libtest registers a function once per stacked `#[test]`, while nextest keys
/// tests by name. Duplicate attributes make the two inventories disagree and
/// silently run the same body twice.
#[test]
fn no_function_carries_duplicate_test_attributes() {
    let crate_root = repo_root().join("crates/team-agent");
    let mut files = Vec::new();
    rust_files(&crate_root.join("src"), &mut files);
    rust_files(&crate_root.join("tests"), &mut files);
    let mut duplicates = Vec::new();
    for path in files {
        let source = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = source.lines().map(str::trim).collect();
        for (index, _line) in lines.iter().enumerate().filter(|(_, line)| **line == "#[test]") {
            let span = lines[index + 1..].iter().take_while(|next| !next.contains("fn "));
            if span.filter(|next| **next == "#[test]").count() > 0 {
                duplicates.push(format!("{}:{}", path.display(), index + 1));
            }
        }
    }
    assert!(duplicates.is_empty(), "stacked duplicate #[test] attributes: {duplicates:#?}");
}
