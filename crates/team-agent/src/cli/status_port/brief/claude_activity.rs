use super::{AttachContext, ProbeResult};
use crate::platform::process_table::{process_tree_from_table, ProcessTable, TableQuery};
use serde_json::Value;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

fn sessions_dir(row: &Value) -> Option<PathBuf> {
    let projects = if !row["rollout_path"].is_null() {
        // <config>/projects/<encoded cwd>/<session>.jsonl
        Path::new(row["rollout_path"].as_str()?).parent()?.parent()?
    } else if !row["claude_projects_root"].is_null() {
        Path::new(row["claude_projects_root"].as_str()?)
    } else {
        let home = std::env::var_os("HOME").filter(|home| !home.is_empty())?;
        return Some(PathBuf::from(home).join(".claude/sessions"));
    };
    if !projects.is_absolute() || projects.file_name()? != "projects" {
        return None;
    }
    Some(projects.parent()?.join("sessions"))
}

pub(super) fn session_activity(
    probe: &ProbeResult,
    target: &AttachContext,
    row: &Value,
) -> Option<&'static str> {
    let key = (target.session.clone(), target.window.clone(), target.pane.clone());
    let root = *probe.pane_pids.get(&key)?;
    let sessions = sessions_dir(row)?;
    let processes = probe
        .claude_processes
        .get_or_init(|| ProcessTable::sample_query(TableQuery::LiveParents));
    // The outer session owns the pane even when it starts another Claude.
    for pid in process_tree_from_table(root, processes) {
        let path = sessions.join(format!("{pid}.json"));
        match path.symlink_metadata() {
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Ok(metadata) if metadata.is_file() => {}
            _ => return None,
        }
        let entry: Value = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
        if entry["pid"].as_u64() != Some(u64::from(pid))
            || entry.get("tmux").is_some_and(|tmux| {
                tmux.as_str().and_then(|s| s.rsplit('.').next()) != Some(target.pane.as_str())
            })
        {
            continue;
        }
        return match entry["status"].as_str()? {
            "busy" | "working" | "waiting" | "shell" => Some("working"),
            "idle" => Some("idle"),
            _ => None,
        };
    }
    None
}
