use crate::platform::process_table::{ProcessTable, SampleCoverage};
use serde_json::json;
use std::path::Path;

#[cfg(test)]
type ProcessTableProbe = fn() -> Result<Vec<String>, String>;

#[cfg(test)]
#[derive(Clone, Copy)]
struct ShutdownTestProbes {
    process_table: Option<ProcessTableProbe>,
    pid_is_alive: Option<fn(u32) -> bool>,
}

#[cfg(test)]
std::thread_local! {
    static SHUTDOWN_TEST_PROBES: std::cell::Cell<ShutdownTestProbes> = const {
        std::cell::Cell::new(ShutdownTestProbes { process_table: None, pid_is_alive: None })
    };
}

#[cfg(test)]
struct ShutdownTestProbeRestore(ShutdownTestProbes);

#[cfg(test)]
impl Drop for ShutdownTestProbeRestore {
    fn drop(&mut self) {
        SHUTDOWN_TEST_PROBES.with(|probes| probes.set(self.0));
    }
}

#[cfg(test)]
pub(crate) fn with_process_table_test_probe<T>(
    probe: ProcessTableProbe,
    run: impl FnOnce() -> T,
) -> T {
    let previous = SHUTDOWN_TEST_PROBES.with(|probes| {
        let previous = probes.get();
        probes.set(ShutdownTestProbes {
            process_table: Some(probe),
            ..previous
        });
        previous
    });
    let _restore = ShutdownTestProbeRestore(previous);
    run()
}

#[cfg(test)]
pub(crate) fn with_pid_liveness_test_probe<T>(
    probe: fn(u32) -> bool,
    run: impl FnOnce() -> T,
) -> T {
    let previous = SHUTDOWN_TEST_PROBES.with(|probes| {
        let previous = probes.get();
        probes.set(ShutdownTestProbes {
            pid_is_alive: Some(probe),
            ..previous
        });
        previous
    });
    let _restore = ShutdownTestProbeRestore(previous);
    run()
}

fn sample_shutdown_processes() -> ProcessTable {
    #[cfg(test)]
    if let Some(probe) = SHUTDOWN_TEST_PROBES.with(|probes| probes.get().process_table) {
        return ProcessTable::sample_with(|| probe().map(ProcessTable::parse));
    }
    ProcessTable::sample()
}

pub(crate) fn probed_process_table() -> Result<ProcessTable, String> {
    let table = sample_shutdown_processes();
    match table.coverage {
        SampleCoverage::Failed(error) => Err(error),
        _ => Ok(table),
    }
}

pub(crate) fn shutdown_table_snapshot(
    workspace: &Path,
    probe_degraded: &mut bool,
    phase: &str,
) -> ProcessTable {
    let table = sample_shutdown_processes();
    // Successful ps output with malformed rows historically kept its usable rows.
    if let SampleCoverage::Failed(error) = &table.coverage {
        *probe_degraded = true;
        let _ = crate::event_log::EventLog::new(workspace).write(
            "shutdown.process_probe_failed",
            json!({ "phase": phase, "probe": "ps_table", "error": error }),
        );
    }
    table
}

pub(crate) fn shutdown_pid_is_alive(pid: u32) -> bool {
    #[cfg(test)]
    if let Some(probe) = SHUTDOWN_TEST_PROBES.with(|probes| probes.get().pid_is_alive) {
        return probe(pid);
    }
    !crate::platform::process::pid_has_exited(pid)
}
