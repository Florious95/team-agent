//! Read-only evidence shared by the registrations in one listing.

use crate::lifecycle::seat_observation::shell_carrier;
use crate::tmux_backend::{self, LeaderPane};
use std::cell::OnceCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Command;

#[derive(Default)]
pub(super) struct Probes {
    sockets: HashMap<PathBuf, Snapshot>,
    processes: OnceCell<Option<HashMap<u32, Process>>>,
}

enum Snapshot {
    Missing,
    Unavailable,
    Panes(HashMap<String, LeaderPane>),
}

pub(super) fn socket_key(endpoint: &str) -> PathBuf {
    let path = tmux_backend::socket_path_for_name(endpoint).unwrap_or_else(|| PathBuf::from(endpoint));
    path.canonicalize().unwrap_or(path)
}

impl Probes {
    pub(super) fn new() -> Self {
        Self::default()
    }

    fn snapshot(&mut self, endpoint: &str) -> &Snapshot {
        let socket = socket_key(endpoint);
        self.sockets.entry(socket.clone()).or_insert_with(|| {
            if socket.is_absolute() && matches!(socket.try_exists(), Ok(false)) {
                return Snapshot::Missing;
            }
            match tmux_backend::TmuxBackend::for_tmux_endpoint(endpoint).leader_panes() {
                Some(panes) => Snapshot::Panes(panes),
                None => Snapshot::Unavailable,
            }
        })
    }

    pub(super) fn leader_pane(
        &mut self,
        socket: &str,
        id: &str,
    ) -> Result<&LeaderPane, &'static str> {
        match self.snapshot(socket) {
            Snapshot::Missing => Err("leader_pane_dead"),
            Snapshot::Unavailable => Err("leader_probe_unavailable"),
            Snapshot::Panes(panes) => panes
                .get(id)
                .filter(|p| !p.exited)
                .ok_or("leader_pane_dead"),
        }
    }

    pub(super) fn provider_exited(
        &self,
        root: u32,
        recorded: Option<&str>,
        provider: Option<&str>,
    ) -> bool {
        let replaced = recorded.is_some_and(|name| !shell_carrier(name));
        if replaced && provider != Some("agy") {
            return true;
        }
        let Some(processes) = self.processes.get_or_init(sample) else {
            return replaced;
        };
        if provider == Some("agy") && has_agy(root, processes) {
            return false;
        }
        replaced || idle_shell(root, processes)
    }
}

struct Process {
    parent: u32,
    group: u32,
    foreground: i32,
    stopped: bool,
    command: String,
}

fn sample() -> Option<HashMap<u32, Process>> {
    // Only this user's processes, including detached wrapper children. Avoid
    // sampling command lines; read native argv only for foreground shells.
    let output = crate::os_probe::bounded_command_output_with_probe(
        Command::new("ps").args(["-x", "-ww", "-o", "pid=,ppid=,pgid=,tpgid=,stat=,comm="]),
        "ps_leader_occupancy",
        None,
    )
    .ok()?;
    if !output.status.success() {
        return None;
    }
    let mut processes = HashMap::new();
    for line in std::str::from_utf8(&output.stdout).ok()?.lines() {
        let mut fields = line.split_whitespace();
        let pid = fields.next()?.parse().ok()?;
        let parent = fields.next()?.parse().ok()?;
        let group = fields.next()?.parse().ok()?;
        let foreground = fields.next()?.parse().ok()?;
        let status = fields.next()?;
        if status.starts_with('Z') {
            continue;
        }
        let stopped = status.starts_with(['T', 't']);
        // macOS comm can be the full executable path, Linux just the basename.
        let command = fields
            .next_back()?
            .rsplit('/')
            .next()?
            .trim_start_matches('-')
            .to_owned();
        processes.insert(
            pid,
            Process {
                parent,
                group,
                foreground,
                stopped,
                command,
            },
        );
    }
    Some(processes)
}

fn idle_shell(root: u32, processes: &HashMap<u32, Process>) -> bool {
    let Some(pane) = processes.get(&root) else {
        return false;
    };
    if pane.foreground <= 0 {
        return false;
    }
    let mut found = false;
    for (&pid, process) in processes {
        // A positive terminal foreground group identifies the same tty even
        // for a suspended background job in a different process group.
        if process.foreground == pane.foreground && process.stopped {
            return false;
        }
        if process.group != pane.foreground as u32 {
            continue;
        }
        if process.foreground != pane.foreground || !shell_carrier(&process.command) {
            return false;
        }
        let Some(argv) = crate::platform::argv::argv_tokens(pid) else {
            return false;
        };
        if argv.is_empty() || argv.iter().skip(1).any(|arg| !arg.starts_with('-')) {
            return false;
        }
        found = true;
    }
    found
}

fn has_agy(root: u32, processes: &HashMap<u32, Process>) -> bool {
    processes.iter().any(|(&pid, process)| {
        process.command == "antigravity"
            && team_agent_contract::host::process::process_executable_path(pid).is_ok_and(|image| {
                super::agy_descendant(root, pid, &image, |child| {
                    processes.get(&child).map(|p| p.parent)
                })
            })
    })
}
