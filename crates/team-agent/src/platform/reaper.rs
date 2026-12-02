//! The only PID signal sequence. A caller supplies ownership proofs, never naked authority.
use super::process::{reap_child_if_possible, terminate_pid, SignalKind};
use std::collections::BTreeSet;
use std::time::{Duration, Instant};

pub(crate) struct PinnedTarget {
    pub(crate) pid: u32,
    pub(crate) birth: String,
}

pub(crate) fn current_birth(pid: u32) -> Option<String> {
    #[cfg(unix)]
    {
        team_agent_contract::host::process::process_birth_identity(pid).ok()
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        None
    }
}

impl PinnedTarget {
    pub(crate) fn matches(&self) -> bool {
        current_birth(self.pid).as_ref() == Some(&self.birth)
    }
}

pub(crate) fn pin(pids: impl IntoIterator<Item = u32>) -> Vec<PinnedTarget> {
    pids.into_iter()
        .filter(|&pid| pid > 1 && pid <= i32::MAX as u32 && pid != std::process::id())
        .filter_map(|pid| {
            Some(PinnedTarget {
                pid,
                birth: current_birth(pid)?,
            })
        })
        .collect()
}

/// Legacy cleanup uses one parent snapshot. Pin and prove the root *before*
/// collecting descendants, then check it again before authorizing any signal.
pub(crate) fn verified_tree(
    root: u32,
    workspace: &std::path::Path,
    caller: &str,
    owner_evidence: &str,
    owns_root: impl Fn() -> bool,
    owns_child: impl Fn(u32) -> bool,
) -> Option<ReapReport> {
    let root_target = pin([root]).pop()?;
    if !owns_root() {
        return None;
    }
    let table =
        super::process_table::ProcessTable::sample_query(super::process_table::TableQuery::Parents);
    let mut targets = pin(table
        .descendants_sorted(root)
        .into_iter()
        .filter(|&pid| pid != root && owns_child(pid)));
    if !root_target.matches() || !owns_root() {
        return None;
    }
    let root_birth = root_target.birth.clone();
    targets.insert(0, root_target);
    let mut hooks = VerifiedHooks {
        workspace,
        caller,
        owner_evidence,
        owns: |pid| {
            if pid == root {
                return owns_root();
            }
            owns_child(pid)
                && match current_birth(root) {
                    Some(current) => current == root_birth && owns_root(),
                    // Escalation can outlive the root. The child still has its own birth pin.
                    None => matches!(
                        super::process::pid_liveness(root),
                        Ok(super::process::ProcessLiveness::Dead)
                    ),
                }
        },
    };
    Some(terminate_pinned(
        targets,
        StopPolicy {
            grace: Duration::from_secs(5),
            final_wait: Duration::from_secs(5),
        },
        &mut hooks,
    ))
}

struct VerifiedHooks<'a, F> {
    workspace: &'a std::path::Path,
    caller: &'a str,
    owner_evidence: &'a str,
    owns: F,
}

impl<F: Fn(u32) -> bool> ReapHooks for VerifiedHooks<'_, F> {
    fn audit(&mut self, pids: &[u32]) -> bool {
        crate::kill_audit::pre_signal_audit(
            &crate::event_log::EventLog::new(self.workspace),
            self.caller,
            &pids.iter().map(u32::to_string).collect::<Vec<_>>(),
            self.workspace,
            None,
            None,
            self.owner_evidence,
            "verified workspace process cleanup",
        )
        .is_ok()
    }
    fn still_owned(&mut self, pid: u32) -> bool {
        (self.owns)(pid)
    }
    fn force_eligible(&mut self, survivors: &[u32]) -> BTreeSet<u32> {
        survivors
            .iter()
            .copied()
            .filter(|&pid| (self.owns)(pid))
            .collect()
    }
    fn gone(&self, target: &PinnedTarget) -> bool {
        !target.matches()
    }
    fn alive(&self, pid: u32) -> bool {
        super::process::pid_is_alive(pid)
    }
}

pub(crate) struct StopPolicy {
    pub(crate) grace: Duration,
    pub(crate) final_wait: Duration,
}

pub(crate) trait ReapHooks {
    fn audit(&mut self, pids: &[u32]) -> bool;
    fn still_owned(&mut self, pid: u32) -> bool;
    fn force_eligible(&mut self, survivors: &[u32]) -> BTreeSet<u32>;
    fn gone(&self, target: &PinnedTarget) -> bool;
    fn alive(&self, pid: u32) -> bool;
}

#[derive(Default)]
pub(crate) struct ReapReport {
    pub(crate) audit_failed: bool,
    pub(crate) signalled: BTreeSet<u32>,
    pub(crate) skipped: BTreeSet<u32>,
    pub(crate) survivors: BTreeSet<u32>,
}

fn wait_until(timeout: Duration, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        let remaining = timeout.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            break;
        }
        std::thread::sleep(Duration::from_millis(25).min(remaining));
    }
}

pub(crate) fn terminate_pinned(
    targets: Vec<PinnedTarget>,
    policy: StopPolicy,
    hooks: &mut dyn ReapHooks,
) -> ReapReport {
    let mut report = ReapReport::default();
    if targets.is_empty() {
        return report;
    }
    let pids: Vec<_> = targets.iter().map(|t| t.pid).collect();
    if !hooks.audit(&pids) {
        report.audit_failed = true;
        report.skipped.extend(pids);
        return report;
    }
    for target in targets.iter().rev() {
        if hooks.still_owned(target.pid) && target.matches() {
            if terminate_pid(target.pid, SignalKind::TerminateGraceful).is_ok() {
                report.signalled.insert(target.pid);
            }
        } else {
            report.skipped.insert(target.pid);
        }
    }
    let mut survivors = Vec::new();
    wait_until(policy.grace, || {
        survivors.clear();
        survivors.extend(targets.iter().filter(|t| {
            reap_child_if_possible(t.pid);
            !hooks.gone(t)
        }));
        survivors.is_empty()
    });
    if !survivors.is_empty() {
        let eligible = hooks.force_eligible(&survivors.iter().map(|t| t.pid).collect::<Vec<_>>());
        for target in survivors.iter().rev() {
            if eligible.contains(&target.pid) && hooks.still_owned(target.pid) && target.matches() {
                if terminate_pid(target.pid, SignalKind::TerminateForce).is_ok() {
                    report.signalled.insert(target.pid);
                }
            } else {
                report.skipped.insert(target.pid);
            }
        }
        wait_until(policy.final_wait, || {
            report.survivors.clear();
            report.survivors.extend(
                survivors
                    .iter()
                    .filter(|t| {
                        reap_child_if_possible(t.pid);
                        hooks.alive(t.pid) && !hooks.gone(t)
                    })
                    .map(|t| t.pid),
            );
            report.survivors.is_empty()
        });
    }
    report
}
