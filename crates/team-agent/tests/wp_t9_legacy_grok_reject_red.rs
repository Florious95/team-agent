#![cfg(unix)]
#[path = "fixtures/wp_t9/mod.rs"]
mod fixture;
use fixture::Case;
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    time::SystemTime,
};

fn launch_files(ws: &Path) -> BTreeMap<PathBuf, (Vec<u8>, SystemTime)> {
    fn visit(ws: &Path, p: &Path, out: &mut BTreeMap<PathBuf, (Vec<u8>, SystemTime)>) {
        if !p.exists() {
            return;
        }
        for ent in fs::read_dir(p).unwrap() {
            let ent = ent.unwrap();
            let path = ent.path();
            if ent.file_type().unwrap().is_dir() {
                visit(ws, &path, out)
            } else {
                out.insert(
                    path.strip_prefix(ws).unwrap().into(),
                    (
                        fs::read(&path).unwrap(),
                        ent.metadata().unwrap().modified().unwrap(),
                    ),
                );
            }
        }
    }
    let mut files = BTreeMap::new();
    for dir in [
        "mcp",
        "provider-env",
        "provider-config/old",
        "copilot-instructions/old",
    ] {
        visit(ws, &ws.join(".team/runtime").join(dir), &mut files);
    }
    files
}
#[test]
fn legacy_bare_grok_refuses_before_worker_materialization() {
    let case = Case::new();
    case.historical("grok", false);
    let row = case.row("old");
    assert_eq!(row["provider"], "grok", "incorrect historical spelling");
    assert!(
        !team_agent::contract_runtime::framework::is_contract(&row),
        "fixture row has native authority"
    );
    let before = launch_files(&case.ws);
    let result = case.seat("reset-agent", "old", &["--discard-session"]);
    assert!(!result.ok, "legacy grok unexpectedly started");
    let msg = result.text.to_lowercase();
    assert!(
        msg.contains("grok")
            && ["legacy", "retired", "no runtime", "excised"]
                .iter()
                .any(|s| msg.contains(s))
            && !["usage:", "owner_refused", "auth failed", "transport error"]
                .iter()
                .any(|s| msg.contains(s)),
        "wrong refusal class: {msg}"
    );
    assert!(
        !std::fs::read_dir(case.root.join("calls"))
            .unwrap()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().starts_with("grok.")),
        "provider invoked before refusal"
    );
    let after = launch_files(&case.ws);
    let paths: std::collections::BTreeSet<_> = before.keys().chain(after.keys()).collect();
    for path in paths {
        assert!(
            before.get(path) == after.get(path),
            "expected zero writes before refusal, found {}",
            path.display()
        );
    }
}
