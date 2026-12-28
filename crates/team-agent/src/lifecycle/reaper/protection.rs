use super::{process_tree_from_table, ProcessInfo, Value};
use crate::lifecycle::carrier::{self, CarrierExemptions};

#[derive(Clone, Debug, Default)]
pub(crate) struct ShutdownProtection {
    pub(crate) pids: std::collections::BTreeSet<u32>,
    pub(crate) pgids: std::collections::BTreeSet<u32>,
    pub(crate) exemptions: CarrierExemptions,
}

impl ShutdownProtection {
    pub(crate) fn contains_pid(&self, pid: u32) -> bool {
        self.pids.contains(&pid)
    }

    pub(crate) fn protect_carriers(&mut self, state: &Value, table: &[ProcessInfo]) {
        extend_protection_with_unowned_carriers(self, state, table);
    }
}

pub(crate) fn extend_protection_with_unowned_carriers(
    protected: &mut ShutdownProtection,
    state: &Value,
    table: &[ProcessInfo],
) {
    for root in protected.exemptions.protected_roots(state, true, None).into_keys() {
        extend_protection_with_process_root(protected, root, table);
    }
}

pub(crate) fn extend_protection_with_process_root(
    protected: &mut ShutdownProtection,
    root: u32,
    table: &[ProcessInfo],
) {
    protected.pids.extend(process_tree_from_table(root, table));
    // Protect containing panes/servers without protecting healthy siblings.
    let mut current = root;
    let mut ancestors = std::collections::BTreeSet::new();
    while current > 1 && ancestors.insert(current) {
        protected.pids.insert(current);
        let Some(process) = table.iter().find(|process| process.pid == current) else {
            break;
        };
        current = process.ppid;
    }
    for process in table
        .iter()
        .filter(|process| protected.pids.contains(&process.pid))
    {
        if let Some(pgid) = process.pgid {
            protected.pgids.insert(pgid);
        }
    }
}

// A workspace cwd is not a team boundary. Protect every observed pane
// tree without both the native session marker and a matching seat carrier.
pub(crate) fn protect_sibling_carriers(
    protected: &mut ShutdownProtection,
    state: &Value,
    table: &[ProcessInfo],
) {
    let team = crate::state::projection::team_state_key(state);
    for (key, peer) in state["teams"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(key, _)| *key != &team)
    {
        for (id, row) in peer["agents"].as_object().into_iter().flatten() {
            let Some(pid) = carrier::pane_pid(row) else { continue };
            if !protected.exemptions.exempts(key, id, row, pid, &carrier::observe(row, pid)) {
                extend_protection_with_process_root(protected, pid, table);
            }
        }
    }
}

pub(crate) fn protect_unverified_panes(
    protected: &mut ShutdownProtection,
    state: &Value,
    table: &[ProcessInfo],
    panes: &[crate::transport::PaneInfo],
    session_owned: bool,
) {
    for pane in panes {
        let Some(pid) = pane.pane_pid else { continue };
        let own = session_owned
            && state["session_name"] == pane.session.as_str()
            && state["agents"].as_object().is_some_and(|rows| {
                rows.values().any(|row| {
                    row["pane_id"] == pane.pane_id.as_str()
                        && crate::lifecycle::carrier::pane_pid(row) == Some(pid)
                        && crate::lifecycle::carrier::observe(row, pid).state
                            == crate::lifecycle::carrier::CarrierState::Possible
                })
            });
        if !own {
            extend_protection_with_process_root(protected, pid, table);
        }
    }
}

/// PERF-6 C-①-1/C-②-4 (N39): the protected set derives from the CALLER's snapshot —
/// the same table the kill/wait sets derive from.
pub(crate) fn shutdown_protection_set(table: &[ProcessInfo]) -> ShutdownProtection {
    let mut protected = ShutdownProtection::default();
    let current = std::process::id();
    protected.pids.insert(current);
    // 0.5.x Windows portability Batch 3: use platform primitive.
    // Windows returns None (no pgid concept) and the branch is
    // skipped honestly.
    if let Some(pgid) = crate::platform::process::current_process_group() {
        protected.pgids.insert(pgid);
    }
    let mut cursor = current;
    let mut seen = std::collections::BTreeSet::new();
    while seen.insert(cursor) {
        let Some(process) = table.iter().find(|process| process.pid == cursor) else {
            break;
        };
        protected.pids.insert(process.pid);
        if let Some(pgid) = process.pgid {
            protected.pgids.insert(pgid);
        }
        if process.ppid == 0 || process.ppid == process.pid {
            break;
        }
        cursor = process.ppid;
    }
    protected
}
