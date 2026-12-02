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
