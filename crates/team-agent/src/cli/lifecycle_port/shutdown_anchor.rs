use super::shutdown_ownership::socket_file_for_endpoint;
use std::path::Path;
use crate::cli::types::CliError;
use serde_json::{Value, json};
use crate::lifecycle::reaper::{ShutdownProtection, extend_protection_with_unowned_carriers};
use crate::platform::process_table::{ProcessRow as ProcessInfo, process_tree_from_table};

///
/// E4 真机 grounded(任何 team 的 shutdown 都不杀任何 team 的 leader 锚 pane):
/// 扫 runtime state 收集所有 leader-anchor pane_id(top-level team_owner /
/// leader_receiver + teams[<key>].* 嵌套形态)。返非空 BTreeSet 给
/// `extend_protection_with_leader_panes` 第二来源用。
///
/// 覆盖场景:
/// - LeaderStartMode::ExecProvider:runtime state team_owner.pane_id 指用户原 tmux
///   pane(非 leader 前缀)→ shutdown 不杀(E4 真机复发修法)
/// - E4b team-in-team:子 team state 的 team_owner.pane_id 指父 team worker pane;
///   父 team state 的 teams.<child>.team_owner.pane_id 同义(若有该字段)
///   → 任一 team 的 shutdown 都不杀任何 team 的 leader 锚 pane
pub(super) fn observed_leader_anchor_pane_ids(
    state: &Value,
    endpoint: Option<&str>,
    panes: &[crate::transport::PaneInfo],
) -> std::collections::BTreeSet<String> {
    let mut anchors = std::collections::BTreeSet::new();
    for scope in std::iter::once(state)
        .chain(state.get("teams").and_then(Value::as_object).into_iter().flat_map(|t| t.values())) {
        let mut scoped_anchors = std::collections::BTreeSet::new();
        push_anchor_pane_id(scope, endpoint, &mut scoped_anchors);
        if scope["leader_receiver"].is_null() {
            if let Some(endpoint) = endpoint {
                // A released child can retain its parent's worker as its owner.
                // Only its own spared session carries a repeat-stop anchor.
                scoped_anchors.extend(panes.iter()
                    .filter(|pane| scope["session_name"].as_str() == Some(pane.session.as_str())
                        && crate::topology::live_leader_anchor(&scope["team_owner"], endpoint, pane))
                    .map(|pane| pane.pane_id.as_str().to_owned()));
            }
        }
        scoped_anchors.retain(|id| !panes.iter().any(|pane| pane.pane_id.as_str() == id.as_str()
            && crate::topology::leader_anchor_occupied_by_worker(scope, state, endpoint.unwrap_or("default"), pane)));
        anchors.extend(scoped_anchors);
    }
    anchors
}

pub fn collect_state_leader_anchor_pane_ids(
    state: &Value,
    endpoint: Option<&str>,
) -> std::collections::BTreeSet<String> {
    let mut out = std::collections::BTreeSet::new();
    push_anchor_pane_id(state, endpoint, &mut out);
    if let Some(teams) = state.get("teams").and_then(Value::as_object) {
        for (_, team_state) in teams {
            push_anchor_pane_id(team_state, endpoint, &mut out);
        }
    }
    out
}

/// E49 (0.3.24 P0, shutdown kills leader CLI): collect worker pane ids on the
/// given `session` from state.agents + teams[*].agents, EXCLUDING any pane id
/// in `leader_anchor_ids`. If an agent has no `pane_id` but its window appears
/// in `live_targets` under the same session, fall back to the live `pane_id`
/// for that window — so we still kill the worker pane via the structural
/// addressing path rather than the session-level `kill_session` that would
/// also end the leader pane (the E49 bug).
pub(super) fn collect_session_worker_panes(
    state: &Value,
    session: &str,
    leader_anchor_ids: &std::collections::BTreeSet<String>,
    live_targets: &[crate::transport::PaneInfo],
) -> Vec<crate::transport::PaneId> {
    let mut seen: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut out: Vec<crate::transport::PaneId> = Vec::new();
    collect_session_worker_panes_from_agents(
        state.get("agents"),
        session,
        leader_anchor_ids,
        live_targets,
        &mut seen,
        &mut out,
    );
    if let Some(teams) = state.get("teams").and_then(Value::as_object) {
        for (_, team_state) in teams {
            collect_session_worker_panes_from_agents(
                team_state.get("agents"),
                session,
                leader_anchor_ids,
                live_targets,
                &mut seen,
                &mut out,
            );
        }
    }
    out
}

fn collect_session_worker_panes_from_agents(
    agents: Option<&Value>,
    session: &str,
    leader_anchor_ids: &std::collections::BTreeSet<String>,
    live_targets: &[crate::transport::PaneInfo],
    seen: &mut std::collections::BTreeSet<String>,
    out: &mut Vec<crate::transport::PaneId>,
) {
    let Some(map) = agents.and_then(Value::as_object) else {
        return;
    };
    for (agent_id, agent) in map {
        let claimed_pane = agent
            .get("pane_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        // Try state-claimed pane id first; cross-check with live_targets to
        // skip dead state entries (a stale pane_id from a respawn).
        if let Some(pane_id) = claimed_pane {
            if leader_anchor_ids.contains(pane_id) {
                continue;
            }
            let in_live = live_targets.iter().any(|info| {
                info.pane_id.as_str() == pane_id && info.session.as_str() == session
            });
            if in_live && seen.insert(pane_id.to_string()) {
                out.push(crate::transport::PaneId::new(pane_id));
                continue;
            }
        }
        // Fallback: agent window + session match a live pane (E43 lineage:
        // tmux respawn-pane bumps the %id while the window stays). Use the
        // live pane id for that window.
        let window = agent
            .get("window")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(agent_id.as_str());
        if let Some(info) = live_targets.iter().find(|info| {
            info.session.as_str() == session
                && info
                    .window_name
                    .as_ref()
                    .is_some_and(|name| name.as_str() == window)
        }) {
            let pane_str = info.pane_id.as_str();
            if leader_anchor_ids.contains(pane_str) {
                continue;
            }
            if seen.insert(pane_str.to_string()) {
                out.push(info.pane_id.clone());
            }
        }
    }
}

/// E49 (0.3.24 P0): emit a structured event documenting the session was
/// spared because it carries a managed-leader anchor pane. Lets operators
/// see why kill_session was skipped.
pub(super) fn event_log_write_session_spared(
    workspace: &Path,
    session: &crate::transport::SessionName,
    leader_anchor_ids: &std::collections::BTreeSet<String>,
) -> Result<(), CliError> {
    let event_log = crate::event_log::EventLog::new(workspace);
    let _ = event_log.write(
        "shutdown.session_spared_managed_leader",
        json!({
            "session": session.as_str(),
            "reason": "managed_leader_anchor_in_session",
            "leader_anchor_pane_ids": leader_anchor_ids.iter().collect::<Vec<_>>(),
        }),
    );
    Ok(())
}

/// Pane IDs are server-local. Exclude proven foreign-endpoint anchors, but
/// retain legacy anchors when their endpoint (or the transport's) is unknown.
fn push_anchor_pane_id(
    state: &Value,
    endpoint: Option<&str>,
    out: &mut std::collections::BTreeSet<String>,
) {
    // Historical owners of stopped children are not live leader leases.
    if state.get("status").and_then(Value::as_str)
        .is_some_and(|status| status.eq_ignore_ascii_case("shutdown")) {
        return;
    }
    for (key, peer_key) in [
        ("team_owner", "leader_receiver"),
        ("leader_receiver", "team_owner"),
    ] {
        let Some(anchor) = state.get(key) else {
            continue;
        };
        let Some(pane_id) = anchor
            .get("pane_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        // team_owner often records only a pane ID; its receiver supplies
        // the endpoint only when it describes that exact same anchor.
        let anchor_endpoint = anchor
            .get("tmux_socket")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                state
                    .get(peer_key)
                    .filter(|peer| peer.get("pane_id").and_then(Value::as_str) == Some(pane_id))
                    .and_then(|peer| peer.get("tmux_socket"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
            });
        if let (Some(anchor_path), Some(transport_path)) = (
            anchor_endpoint.and_then(socket_file_for_endpoint),
            endpoint
                .filter(|s| !s.is_empty())
                .and_then(socket_file_for_endpoint),
        ) {
            let anchor_path = anchor_path.canonicalize().unwrap_or(anchor_path);
            let transport_path = transport_path.canonicalize().unwrap_or(transport_path);
            if anchor_path != transport_path {
                continue;
            }
        }
        out.insert(pane_id.to_string());
    }
}

/// E4 真机 grounded(cross-socket):收 runtime state 中所有记录的 tmux_socket
/// endpoint(top-level + teams[<key>] 嵌套形态;team_owner / leader_receiver
/// 任一字段)。owner_bind 在 claim 时把 leader pane 所在 socket 记进
/// leader_receiver.tmux_socket(evidence:/测试rust版本/4 runtime state),用作
/// 跨 socket 查 leader pane → pane_pid 的真相源。
fn collect_state_recorded_tmux_sockets(state: &Value) -> std::collections::BTreeSet<String> {
    let mut out = std::collections::BTreeSet::new();
    push_recorded_tmux_socket(state, &mut out);
    if let Some(teams) = state.get("teams").and_then(Value::as_object) {
        for (_, team_state) in teams {
            push_recorded_tmux_socket(team_state, &mut out);
        }
    }
    out
}

fn push_recorded_tmux_socket(state: &Value, out: &mut std::collections::BTreeSet<String>) {
    for key in &["team_owner", "leader_receiver"] {
        if let Some(socket) = state
            .get(*key)
            .and_then(|v| v.get("tmux_socket"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            out.insert(socket.to_string());
        }
    }
}

///
/// B5/F2 + E4 真机 grounded(任何 team 的 shutdown 都不杀任何 team 的 leader 锚 pane):
/// the leader terminal's pane process tree joins the protected set (same set, same
/// mechanism as the invoker ancestry) so the workspace residual sweep's cmdline/cwd
/// matching cannot reap the leader — including when ANOTHER team's bare shutdown
/// runs, where the leader is never in the invoker's ancestry.
///
/// 0.4.x (CR R3): leader shell wrapper interaction. The leader pane's
/// controlling process is the `sh -lc` wrapper that runs Claude as a
/// CHILD. When Claude exits, the wrapper records the marker and replaces
/// its command with the inert `/bin/sh -c` tail (which ignores INT/QUIT
/// and does not read pane stdin). Because this function protects by
/// `pane.pane_pid` (Source 1 & 2), that tail is covered by the same
/// protection set — shutdown will NOT treat it as a stray process.
/// This protection is currently untested; the former claim that
/// `leader_fallback_shell_protected_when_provider_exited` verified it
/// referred to a test absent from this repository (A-46).
///
/// Two leader-pane sources(N39 双来源,真机 grounded):
/// 1. **Session prefix**: tmux session starts with `team-agent-leader-`(契约 grounded;
///    覆盖 LeaderStartMode::NewTmuxSession / AttachExisting).
/// 2. **runtime state anchors**(E4 修法):state.team_owner.pane_id / state.leader_receiver.pane_id
///    在 top-level **和** teams[<key>].* 都扫(N39 任何 team 的 leader 锚 pane);
///    覆盖 LeaderStartMode::ExecProvider(用户 in_tmux 直接 exec,session 名是用户原
///    `main`/`0`/whatever,不带 leader 前缀 — 此前 B5 三犯保护集漏覆盖)+ E4b
///    team-in-team(子 team 的 leader 锚 = 父 team worker pane,window 名是 agent id
///    也不带 leader 前缀)。
pub(crate) fn extend_protection_with_leader_panes(
    protected: &mut ShutdownProtection,
    transport: &dyn crate::transport::Transport,
    state: &Value,
    table: &[ProcessInfo],
) {
    extend_protection_with_unowned_carriers(protected, state, table);
    let mut leader_pane_pids: Vec<u32> = Vec::new();
    #[cfg(unix)]
    for row in std::iter::once(state).chain(
        state["teams"]
            .as_object()
            .into_iter()
            .flat_map(|v| v.values()),
    ) {
        use crate::leader::start::rpc::process;
        let owner = &row["team_owner"];
        if let Some(pid) = process::pid(owner).filter(|_| process::alive(owner) == Some(true)) {
            leader_pane_pids.push(pid);
        }
    }
    let pane_targets = transport.list_targets().unwrap_or_default();
    // Source 1: session 前缀过滤(原 B5 实现)— per-workspace socket。
    leader_pane_pids.extend(
        pane_targets
            .iter()
            .filter(|pane| {
                pane.session
                    .as_str()
                    .starts_with(crate::leader::LEADER_SESSION_PREFIX)
            })
            .filter_map(|pane| pane.pane_pid),
    );
    // Source 2: runtime state team_owner / leader_receiver 真锚 pane_id(top-level +
    // teams[*]),per-workspace socket 命中。
    let anchor_pane_ids = observed_leader_anchor_pane_ids(
        state, transport.tmux_endpoint().as_deref(), &pane_targets);
    leader_pane_pids.extend(
        pane_targets
            .iter()
            .filter(|pane| anchor_pane_ids.contains(pane.pane_id.as_str()))
            .filter_map(|pane| pane.pane_pid),
    );
    // Source 3 (E4 真机 grounded · cross-socket):leader 锚 pane 可能在【别的
    // tmux socket】上 — LeaderStartMode::ExecProvider 真实场景里用户 in_tmux
    // 起 `team-agent claude`,leader pane 留在用户【默认 socket】,而 shutdown
    // 的 transport 走 per-workspace `ta-<hash>` socket,list_targets 看不见。
    // 从 runtime state 读 leader_receiver/team_owner.tmux_socket(claim 时
    // owner_bind 记录,见 evidence /测试rust版本/4 runtime state),查那个 socket
    // 的 list_targets 找 anchor pane_id → pane_pid → 进入 process_tree 保护。
    // 不在 state 中的 socket 不查(MUST-17 不撒宽 / 不主动枚举全机器 sockets)。
    for socket_endpoint in collect_state_recorded_tmux_sockets(state) {
        let cross_backend =
            crate::tmux_backend::TmuxBackend::for_tmux_endpoint(&socket_endpoint);
        let cross_panes =
            <crate::tmux_backend::TmuxBackend as crate::transport::Transport>::list_targets(
                &cross_backend,
            )
            .unwrap_or_default();
        let anchor_pane_ids = observed_leader_anchor_pane_ids(
            state, Some(&socket_endpoint), &cross_panes);
        leader_pane_pids.extend(
            cross_panes
                .iter()
                .filter(|pane| anchor_pane_ids.contains(pane.pane_id.as_str()))
                .filter_map(|pane| pane.pane_pid),
        );
    }
    leader_pane_pids.sort_unstable();
    leader_pane_pids.dedup();
    if leader_pane_pids.is_empty() {
        return;
    }
    for root in &leader_pane_pids {
        for pid in process_tree_from_table(*root, table) {
            protected.pids.insert(pid);
            if let Some(pgid) = table
                .iter()
                .find(|process| process.pid == pid)
                .and_then(|process| process.pgid)
            {
                protected.pgids.insert(pgid);
            }
        }
    }
    // The tmux SERVER carrying the leader pane must survive too: its command line
    // contains the workspace path (it was started with the worker spawn command), so
    // the residual sweep matches it, and killing the server SIGHUPs every pane —
    // including the protected leader — bypassing per-pid protection. Protect the
    // server pid itself (NOT its tree: worker panes must still die).
    for pane_pid in &leader_pane_pids {
        if let Some(server) = table
            .iter()
            .find(|process| process.pid == *pane_pid)
            .and_then(|pane| table.iter().find(|process| process.pid == pane.ppid))
            .filter(|server| server.pid > 1)
        {
            protected.pids.insert(server.pid);
            if let Some(pgid) = server.pgid {
                protected.pgids.insert(pgid);
            }
        }
    }
}

// 0.5.x Windows portability Batch 3: the four inline helpers
// (send_process_signal, send_process_signal_group,
// reap_child_if_possible, process_is_live) have been replaced
// by direct calls through `crate::platform::process::*` at the
// shutdown callsites above. The private helpers are removed so
// there's a single source of truth for signal/waitpid/liveness
// semantics; Unix behavior is byte-preserving (SignalKind maps
// 1:1 to SIGTERM/SIGKILL, ProcessLiveness::Live == the previous
// `kill(pid, 0) == 0 || EPERM` branch).

pub(super) fn path_is_under(path: &Path, root: &Path) -> bool {
    let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    path == root || path.starts_with(root)
}
