#![deny(dead_code, unused_imports)]
mod protection;
mod sample;
use crate::event_log::EventLog;
use crate::platform::process_table::{
    process_tree_from_table, ProcessRow as ProcessInfo, ProcessTable,
};
use crate::platform::reaper::{self, PinnedTarget, ReapHooks, StopPolicy};
pub(crate) use protection::{
    extend_protection_with_process_root,
    protect_sibling_carriers, protect_unverified_panes, shutdown_protection_set,
    ShutdownProtection,
};
pub(crate) use sample::shutdown_table_snapshot;
use sample::{probed_process_table, shutdown_pid_is_alive};
#[cfg(test)]
pub(crate) use sample::{with_pid_liveness_test_probe, with_process_table_test_probe};
use serde_json::{json, Value};
use std::{collections::BTreeSet, path::Path, time::Duration};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ShutdownReapScope {
    Workspace,
    ScopedTeam,
}

pub(crate) fn state_process_roots(state: &Value, scope: ShutdownReapScope) -> Vec<u32> {
    let mut out = Vec::new();
    collect_agent_process_roots(state, &mut out);
    if scope == ShutdownReapScope::Workspace {
        if let Some(teams) = state.get("teams").and_then(Value::as_object) {
            for team in teams.values() {
                collect_agent_process_roots(team, &mut out);
            }
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

fn collect_agent_process_roots(state: &Value, out: &mut Vec<u32>) {
    let Some(agents) = state.get("agents").and_then(Value::as_object) else {
        return;
    };
    for agent in agents.values() {
        for key in ["provider_pid", "process_id", "pid", "child_pid", "pane_pid"] {
            if let Some(pid) = agent.get(key).and_then(value_u32) {
                if crate::lifecycle::carrier::observe(agent, pid).state
                    == crate::lifecycle::carrier::CarrierState::Possible
                {
                    out.push(pid);
                }
            }
        }
    }
}

pub(crate) fn value_u32(value: &Value) -> Option<u32> {
    value
        .as_u64()
        .and_then(|pid| u32::try_from(pid).ok())
        .or_else(|| value.as_str().and_then(|pid| pid.parse::<u32>().ok()))
        .filter(|pid| *pid > 0)
}

pub(crate) fn wait_for_processes_gone(pids: &[u32], timeout: std::time::Duration) {
    let start = std::time::Instant::now();
    loop {
        for pid in pids {
            crate::platform::process::reap_child_if_possible(*pid);
        }
        let elapsed = start.elapsed();
        if !pids.iter().any(|pid| shutdown_pid_is_alive(*pid)) || elapsed >= timeout {
            return;
        }
        std::thread::sleep(
            std::time::Duration::from_millis(25).min(timeout.saturating_sub(elapsed)),
        );
    }
}

pub(crate) fn process_residuals(
    workspace: &Path,
    team: Option<&str>,
    root_pids: &[u32],
    protected: &ShutdownProtection,
    table: &ProcessTable,
) -> Vec<Value> {
    // A surviving child may already have been reparented after tmux exited.
    // Keep its pinned identity in the receipt without granting signal authority.
    let survivors: BTreeSet<_> = protected.exemptions.survivors().collect();
    let mut residuals = matched_processes(workspace, root_pids, protected, table);
    let mut seen = residuals
        .iter()
        .map(|process| process.pid)
        .collect::<std::collections::BTreeSet<_>>();
    // A matching argv is evidence for the receipt, never authority to signal.
    for process in table.iter() {
        if protected.contains_pid(process.pid) || seen.contains(&process.pid) {
            continue;
        }
        if survivors.contains(&process.pid) {
            seen.insert(process.pid);
            residuals.push(process.clone());
            continue;
        }
        let argv = crate::platform::argv::argv_tokens(process.pid);
        // The verification snapshot still has the process title when a native
        // argv probe is unavailable. Neither observation grants signal authority.
        let argv = argv.as_deref().unwrap_or(std::slice::from_ref(&process.command));
        if argv_names_team(argv, workspace, team) {
            // Only discount argv-only matches. A recorded worker or its child
            // remains a residual even if its arguments resemble an observer.
            #[cfg(unix)]
            if is_cli_observer(process.pid, argv) { continue; }
            seen.insert(process.pid);
            residuals.push(process.clone());
        }
    }
    for pid in root_pids.iter().chain(&survivors) {
        if !protected.contains_pid(*pid) && seen.insert(*pid) {
            residuals.push(ProcessInfo {
                pid: *pid,
                ppid: 0,
                pgid: None,
                session: None,
                command: String::new(),
            });
        }
    }
    residuals
        .into_iter()
        .filter(|p| (!root_pids.contains(&p.pid) && !survivors.contains(&p.pid)) || shutdown_pid_is_alive(p.pid))
        .map(|process| {
            json!({
                "pid": process.pid,
                "ppid": process.ppid,
                "pgid": process.pgid,
                "session": process.session,
                "command": process.command,
            })
        })
        .collect()
}

#[cfg(unix)]
fn is_cli_observer(pid: u32, argv: &[String]) -> bool {
    use team_agent_contract::host::process::process_executable_path;
    let [_, command, args @ ..] = argv else { return false; };
    let observer = match command.as_str() {
        "status" | "locate" | "inbox" | "approvals" => true,
        "team" => args.first().is_some_and(|arg| arg == "status"),
        "schedule" => args.first().is_some_and(|arg| arg == "list"),
        "doctor" => !args.iter().any(|arg| matches!(arg.as_str(), "--fix" | "--fix-schema" | "--cleanup-orphans")),
        _ => false,
    };
    // The kernel image, not argv[0] or a flattened process title, identifies
    // this CLI even when invoked through a differently named symlink.
    observer && process_executable_path(pid).is_ok_and(|image|
        process_executable_path(std::process::id()).is_ok_and(|ours| image == ours))
}

fn argv_names_team(argv: &[String], workspace: &Path, team: Option<&str>) -> bool {
    let matches_team = |id: &str| !id.is_empty() && team.is_none_or(|team| team == id);
    let flags_match = |args: &[String]| {
        args.iter().enumerate().any(|(i, arg)| {
            let value = if arg == "--team" { args.get(i + 1).map(String::as_str) }
                else { arg.strip_prefix("--team=") };
            value.is_some_and(matches_team)
        }) && crate::platform::argv::argv_names_workspace(args, workspace)
    };
    if flags_match(argv) || argv.first().is_some_and(|title| {
        title.contains(" --workspace")
            && flags_match(&title.split_whitespace().map(str::to_owned).collect::<Vec<_>>())
    }) {
        return true;
    }
    // Some providers expose a flattened process title in argv[0]. Decode one
    // JSON value (later flags are not part of it), rather than substring-matching IDs.
    let title_config = argv.first().and_then(|title| title.split_once(" --mcp-config "))
        .map(|(_, config)| config);
    argv.windows(2).filter(|args| args[0] == "--mcp-config").map(|args| args[1].as_str())
        .chain(title_config).any(|raw| {
        let Some(Ok(config)) = serde_json::Deserializer::from_str(raw).into_iter::<Value>().next()
            else { return false };
        config["mcpServers"].as_object().is_some_and(|servers| servers.values().any(|server| {
            let Some(args) = server["args"].as_array() else { return false };
            let args: Vec<_> = args.iter().filter_map(Value::as_str).map(str::to_owned).collect();
            args.first().is_some_and(|s| s == "mcp-server")
                && (flags_match(&args) || (team.is_none()
                    && crate::platform::argv::argv_names_workspace(&args, workspace)))
        }))
    })
}

pub(crate) fn matched_processes(
    workspace: &Path,
    root_pids: &[u32],
    protected: &ShutdownProtection,
    table: &ProcessTable,
) -> Vec<ProcessInfo> {
    let root_tree = root_pids
        .iter()
        .flat_map(|pid| process_tree_from_table(*pid, table))
        .filter(|pid| !protected.contains_pid(*pid))
        .collect::<std::collections::BTreeSet<_>>();
    table
        .iter()
        .filter(|process| !protected.contains_pid(process.pid))
        .filter(|process| root_tree.contains(&process.pid))
        .filter(|process| names_workspace(process.pid, workspace))
        .cloned()
        .collect()
}

fn names_workspace(pid: u32, workspace: &Path) -> bool {
    crate::platform::argv::argv_tokens(pid)
        .is_some_and(|tokens| crate::platform::argv::argv_names_workspace(&tokens, workspace))
}

struct ShutdownHooks<'a> {
    workspace: &'a Path,
    state: &'a Value,
    table: &'a [ProcessInfo],
    event_log: &'a EventLog,
    protected: ShutdownProtection,
}

impl ReapHooks for ShutdownHooks<'_> {
    fn audit(&mut self, pids: &[u32]) -> bool {
        let targets = pids.iter().map(u32::to_string).collect::<Vec<_>>();
        let ok = crate::kill_audit::pre_signal_audit(
            self.event_log,
            "shutdown.process_tree",
            &targets,
            self.workspace,
            self.state.get("team_key").and_then(Value::as_str),
            crate::state::projection::session_generation(self.state),
            "argv+cwd+state_pid_tree",
            "positive per-pid process ownership",
        )
        .is_ok();
        self.protected.protect_carriers(self.state, self.table);
        ok
    }
    fn still_owned(&mut self, pid: u32) -> bool {
        !self.protected.contains_pid(pid) && names_workspace(pid, self.workspace)
    }
    fn gone(&self, target: &PinnedTarget) -> bool {
        crate::platform::process::pid_has_exited(target.pid)
    }
    fn force_eligible(&mut self, survivors: &[u32]) -> BTreeSet<u32> {
        let Ok(live) = probed_process_table() else {
            return BTreeSet::new();
        };
        self.protected.protect_carriers(self.state, &live);
        survivors
            .iter()
            .copied()
            .filter(|pid| {
                self.table
                    .iter()
                    .find(|p| p.pid == *pid)
                    .zip(live.iter().find(|p| p.pid == *pid))
                    .is_some_and(|(before, after)| {
                        before.ppid == after.ppid && before.command == after.command
                    })
            })
            .collect()
    }
    fn alive(&self, pid: u32) -> bool {
        shutdown_pid_is_alive(pid)
    }
}

pub(crate) fn reap_process_tree(
    workspace: &Path,
    state: &Value,
    root_pids: &[u32],
    protected: &ShutdownProtection,
    table: &[ProcessInfo],
    event_log: &EventLog,
) {
    let mut hooks = ShutdownHooks {
        workspace,
        state,
        table,
        event_log,
        protected: protected.clone(),
    };
    hooks.protected.protect_carriers(state, table);
    let mut seen = BTreeSet::new();
    let targets = reaper::pin(
        root_pids
            .iter()
            .flat_map(|root| process_tree_from_table(*root, table))
            .filter(|pid| {
                seen.insert(*pid) && table.iter().any(|p| p.pid == *pid) && hooks.still_owned(*pid)
            }),
    );
    reaper::terminate_pinned(
        targets,
        StopPolicy {
            grace: Duration::from_millis(150),
            final_wait: Duration::from_secs(1),
        },
        &mut hooks,
    );
}
