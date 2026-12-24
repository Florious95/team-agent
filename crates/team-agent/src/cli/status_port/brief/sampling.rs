use super::*;

struct EndpointSampling<'a> {
    list_panes: &'a dyn Fn(&str) -> Option<String>,
    processes: &'a dyn Fn(&BTreeSet<u32>) -> BTreeMap<u32, ProcessSnapshot>,
}

fn sample_registered_endpoints(
    nodes: &[RegisteredNode],
    sampling: &EndpointSampling<'_>,
) -> BTreeMap<String, Option<ProbeResult>> {
    let mut endpoints = BTreeMap::new();
    for endpoint in nodes.iter().filter_map(|node| node.endpoint.as_deref()) {
        if !endpoints.contains_key(endpoint) {
            let sample = (sampling.list_panes)(endpoint)
                .map(|panes| sample_native_panes(&panes, endpoint, nodes, sampling.processes));
            endpoints.insert(endpoint.to_owned(), sample);
        }
    }
    endpoints
}

pub(super) fn sample_native_panes(
    output: &str,
    endpoint: &str,
    registered: &[RegisteredNode],
    snapshots: impl FnOnce(&BTreeSet<u32>) -> BTreeMap<u32, ProcessSnapshot>,
) -> ProbeResult {
    let panes: Vec<_> = output.lines().filter_map(native_pane_fields).collect();
    let pids = panes
        .iter()
        .filter_map(|fields| native_pane_pid(fields[3]))
        .collect::<BTreeSet<_>>();
    let processes = if pids.is_empty() {
        BTreeMap::new()
    } else {
        snapshots(&pids)
    };
    let exited = panes.iter().filter(|fields| {
        native_pane_pid(fields[3]).and_then(|pid| processes.get(&pid)).is_some_and(|p| p.zombie)
    }).map(|fields| (fields[0].to_string(), fields[1].to_string(), fields[2].to_string())).collect();
    let mut result = ProbeResult { exited, ..ProbeResult::default() };
    for fields in panes {
        let Some(node) = parse_native_pane(fields, endpoint, registered, &processes) else {
            continue;
        };
        if let Some(pid) = native_pane_pid(fields[3]) {
            let key = (node.session.clone(), node.window.clone(), node.pane.clone());
            result.pane_pids.insert(key, pid);
        }
        result.nodes.push(node);
    }
    result
}

pub(super) fn native_pane_fields(line: &str) -> Option<[&str; 5]> {
    let mut fields = line.split('\t');
    let session = fields.next()?;
    let window = fields.next()?;
    let pane = fields.next()?;
    let pid = fields.next().unwrap_or_default();
    let command = fields.next().unwrap_or_default();
    if session.is_empty() || window.is_empty() || pane.is_empty() {
        return None;
    }
    Some([session, window, pane, pid, command])
}

fn native_pane_pid(pid: &str) -> Option<u32> {
    pid.parse::<u32>()
        .ok()
        .filter(|pid| *pid > 0 && *pid <= i32::MAX as u32)
}

pub(super) fn run_native_tmux_list_panes(endpoint: &str) -> Option<String> {
    const FORMAT: &str =
        "#{session_name}\t#{window_name}\t#{pane_id}\t#{pane_pid}\t#{pane_current_command}";
    let flag = if Path::new(endpoint).is_absolute() {
        "-S"
    } else {
        "-L"
    };
    let output = Command::new("tmux")
        .arg(flag)
        .arg(endpoint)
        .args(["list-panes", "-a", "-F", FORMAT])
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8(output.stdout).ok())?
}

fn parse_native_pane(
    fields: [&str; 5],
    endpoint: &str,
    registered: &[RegisteredNode],
    processes: &BTreeMap<u32, ProcessSnapshot>,
) -> Option<ProbeNode> {
    let [session, window, pane, pid, _] = fields;
    let session = session.to_string();
    let window = window.to_string();
    let pane = pane.to_string();
    let matched = registered.iter().find(|node| {
        node.endpoint.as_deref() == Some(endpoint)
            && node.session.as_deref() == Some(session.as_str())
            && node.window.as_deref().is_none_or(|value| value == window)
            && node.pane.as_deref() == Some(pane.as_str())
    });
    if !pid.is_empty() {
        let snapshot = processes.get(&native_pane_pid(pid)?)?;
        if snapshot.zombie {
            return None;
        }
    }
    let provider = matched
        .map(|node| node.provider.clone())
        .unwrap_or_else(|| "unknown".to_string());
    Some(ProbeNode {
        socket: endpoint.to_string(),
        session: session.clone(),
        window: window.clone(),
        pane,
        provider,
        activity: "unknown".to_string(),
        health: "unknown".to_string(),
        session_name: Some(session),
        evidence_method: Some("native_tmux".to_string()),
    })
}

pub(super) struct ProcessSnapshot {
    pub(super) zombie: bool,
}

pub(super) fn process_snapshot_command(pids: &BTreeSet<u32>) -> Command {
    let pids = pids
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let mut command = Command::new("ps");
    command.args(["-o", "pid=,ppid=,stat=,comm=", "-p", &pids]);
    command
}

fn process_snapshots(pids: &BTreeSet<u32>) -> BTreeMap<u32, ProcessSnapshot> {
    if pids.is_empty() {
        return BTreeMap::new();
    }
    let Ok(output) = process_snapshot_command(pids).output() else {
        return BTreeMap::new();
    };
    if !output.status.success() {
        return BTreeMap::new();
    }
    parse_process_snapshots(&output.stdout, pids)
}

pub(super) fn parse_process_snapshots(
    bytes: &[u8],
    requested: &BTreeSet<u32>,
) -> BTreeMap<u32, ProcessSnapshot> {
    let mut snapshots = BTreeMap::<u32, ProcessSnapshot>::new();
    let output = String::from_utf8_lossy(bytes);
    for line in output.lines() {
        let mut fields = line.split_whitespace();
        let Some(pid) = fields.next().and_then(native_pane_pid) else {
            continue;
        };
        if !requested.contains(&pid) {
            continue;
        }
        let Some(_ppid) = fields.next() else {
            continue;
        };
        let Some(stat) = fields.next() else {
            continue;
        };
        let zombie = stat.contains('Z');
        snapshots
            .entry(pid)
            .and_modify(|snapshot| snapshot.zombie |= zombie)
            .or_insert(ProcessSnapshot { zombie });
    }
    snapshots
}

pub(super) fn probe_registered_endpoints(nodes: &[RegisteredNode]) -> BTreeMap<String, Option<ProbeResult>> {
    // Production never searches for or executes the legacy nodeprobe fixture.
    #[cfg(test)]
    if TEST_NODEPROBE.with(|slot| slot.borrow().is_some()) {
        return probe_registered_endpoints_with_test_nodeprobe(nodes);
    }
    let sampling = EndpointSampling {
        list_panes: &run_native_tmux_list_panes,
        processes: &process_snapshots,
    };
    sample_registered_endpoints(nodes, &sampling)
}
