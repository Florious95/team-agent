//! Read-only evidence shared by the registrations in one listing.

use crate::lifecycle::seat_observation::shell_carrier;
use crate::tmux_backend::{self, CommandOutput, CommandRunner, LeaderPane, RealCommandRunner};
use serde_json::Value;
use std::cell::OnceCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, OnceLock};

#[derive(Default)]
pub(super) struct Probes {
    sockets: HashMap<PathBuf, Snapshot>,
    processes: OnceCell<Option<HashMap<u32, Process>>>,
}

enum Snapshot {
    Missing,
    NoServer,
    Unavailable,
    Panes(HashMap<String, LeaderPane>),
}

// leader_panes deliberately collapses all client failures to None. Preserve
// only the exact endpoint-bound no-server reply for member visibility, without
// retrying a failed or timed-out probe or changing leader classification.
struct PaneProbe {
    socket: PathBuf,
    no_server: Arc<OnceLock<()>>,
}

impl CommandRunner for PaneProbe {
    fn run(&self, argv: &[String]) -> std::io::Result<CommandOutput> {
        let output = RealCommandRunner.run(argv)?;
        if output.code == Some(1)
            && output.stdout.is_empty()
            && self.socket.is_absolute()
            && output.stderr == format!("no server running on {}\n", self.socket.display())
        {
            let _ = self.no_server.set(());
        }
        Ok(output)
    }
}

impl Probes {
    pub(super) fn new() -> Self {
        Self::default()
    }

    fn snapshot(&mut self, endpoint: &str) -> &Snapshot {
        let socket =
            tmux_backend::socket_path_for_name(endpoint).unwrap_or_else(|| PathBuf::from(endpoint));
        let key = socket.canonicalize().unwrap_or_else(|_| socket.clone());
        self.sockets.entry(key).or_insert_with(|| {
            if socket.is_absolute() && matches!(socket.try_exists(), Ok(false)) {
                return Snapshot::Missing;
            }
            let no_server = Arc::new(OnceLock::new());
            let probe = PaneProbe {
                socket,
                no_server: no_server.clone(),
            };
            let backend =
                tmux_backend::TmuxBackend::with_runner_for_tmux_endpoint(Box::new(probe), endpoint);
            match backend.leader_panes() {
                Some(panes) => Snapshot::Panes(panes),
                None if no_server.get().is_some() => Snapshot::NoServer,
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
            Snapshot::NoServer | Snapshot::Unavailable => Err("leader_probe_unavailable"),
            Snapshot::Panes(panes) => panes
                .get(id)
                .filter(|p| !p.exited)
                .ok_or("leader_pane_dead"),
        }
    }

    pub(super) fn all_closed(&mut self, team: &Value) -> bool {
        let Some(members) = team["agents"].as_object() else {
            return false;
        };
        !members.is_empty() && members.values().all(|member| self.closed(team, member))
    }

    fn closed(&mut self, team: &Value, member: &Value) -> bool {
        let terminal = match member["status"].as_str() {
            Some("starting") => return false,
            Some("stopped" | "removed" | "dead" | "terminated") => true,
            _ => false,
        };
        let field = |key: &str| member[key].as_str().filter(|s| !s.is_empty());
        let Some(id) = field("pane_id").or_else(|| field("native_pane")) else {
            return terminal;
        };
        if !id
            .strip_prefix('%')
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        {
            return terminal;
        }
        let endpoint = field("native_endpoint").map(str::to_owned).or_else(|| {
            [member, team].into_iter().find_map(|row| {
                tmux_backend::runtime_tmux_endpoint_from_state_pub(Some(row)).map(|v| v.0)
            })
        });
        let Some(endpoint) = endpoint else {
            return terminal;
        };
        match self.snapshot(&endpoint) {
            Snapshot::Missing | Snapshot::NoServer => true,
            Snapshot::Unavailable => terminal,
            // Even a different PID occupying the pane defeats a claim of closure.
            Snapshot::Panes(panes) => panes.get(id).is_none_or(|p| p.exited),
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
