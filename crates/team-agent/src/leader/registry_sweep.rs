//! Best-effort cleanup after a successful binding publication.
use super::registry::{read_all_entries_with_bytes, registry_dir, RegistryLock};
use std::fs;
use std::path::{Component, Path};

pub(super) fn temporary(workspace: &Path) -> bool {
    const ROOTS: [&str; 6] = [
        "/tmp",
        "/var/tmp",
        "/var/folders",
        "/private/tmp",
        "/private/var/tmp",
        "/private/var/folders",
    ];
    workspace.is_absolute()
        && !workspace.components().any(|c| c == Component::ParentDir)
        && ROOTS.iter().any(|root| {
            workspace
                .strip_prefix(root)
                .is_ok_and(|tail| !tail.as_os_str().is_empty())
        })
}

pub(super) fn missing(workspace: &Path) -> bool {
    fs::symlink_metadata(workspace.components().as_path())
        .is_err_and(|err| err.kind() == std::io::ErrorKind::NotFound)
}

pub(crate) fn after_binding(log: &crate::event_log::EventLog) {
    let Some(dir) = registry_dir() else { return };
    let candidates: Vec<_> = read_all_entries_with_bytes()
        .into_iter()
        .filter_map(|(path, entry, bytes)| {
            let workspace = entry?.workspace;
            (temporary(&workspace) && missing(&workspace)).then_some((path, workspace, bytes?))
        })
        .collect();
    if candidates.is_empty() {
        return;
    }

    let removed = {
        // Acquire the existing registry lock once, without creating a directory.
        let Some(_guard) = RegistryLock::acquire(&dir) else {
            return;
        };
        candidates
            .into_iter()
            .filter(|(path, workspace, bytes)| {
                fs::read(path).is_ok_and(|current| current == *bytes)
                    && missing(workspace)
                    && fs::remove_file(path).is_ok()
            })
            .count()
    };
    if removed != 0 {
        let _ = log.write(
            "leader_registry.swept",
            serde_json::json!({"removed": removed}),
        );
    }
}
