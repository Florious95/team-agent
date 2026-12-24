
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use crate::platform::process_table::{ProcessRow, ProcessTable, TableQuery};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::cli::CliError;
use crate::coordinator::{coordinator_metadata_ok, pid_is_running, read_coordinator_metadata};
use crate::coordinator::health::{read_pid_file, proven_absent};
use crate::coordinator::types::{
    CoordinatorMetadata, OrphanReason, Pid, WorkspacePath, PROTOCOL_VERSION,
};
// Phase 1d Batch 6: `TmuxBackend` import removed — all sites now use
// `transport_factory::tmux_socket_name_transport` for grep-visibility.
use crate::transport::{SessionName, Transport};

#[derive(Debug, Clone)]
struct OrphanRecord {
    kind: &'static str,
    pid: Option<Pid>,
    session: Option<String>,
    tmux_socket: Option<String>,
    workspace: Option<PathBuf>,
    reason: OrphanReason,
    command: Option<String>,
    action: &'static str,
}

#[derive(Debug, Clone)]
struct ScanReport {
    scanned: usize,
    leader_pids: BTreeSet<u32>,
    orphans: Vec<OrphanRecord>,
    ignored_foreign: Vec<OrphanRecord>,
}

#[derive(Debug, Clone)]
pub(crate) enum OrphanScanScope {
    CurrentWorkspace {
        canonical_current_workspace: PathBuf,
    },
}

impl OrphanScanScope {
    fn current_workspace(workspace: &Path) -> Self {
        Self::CurrentWorkspace {
            canonical_current_workspace: canonicalize_workspace(workspace),
        }
    }

    fn workspace(&self) -> &Path {
        match self {
            Self::CurrentWorkspace {
                canonical_current_workspace,
            } => canonical_current_workspace,
        }
    }
}

fn canonicalize_workspace(workspace: &Path) -> PathBuf {
    std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf())
}

fn workspace_matches_scope(scope: &OrphanScanScope, workspace: &Path) -> bool {
    match scope {
        OrphanScanScope::CurrentWorkspace {
            canonical_current_workspace,
        } => canonicalize_workspace(workspace) == *canonical_current_workspace,
    }
}

fn assert_current_workspace_orphan(orphan: &OrphanRecord, scope: &OrphanScanScope) -> bool {
    orphan
        .workspace
        .as_deref()
        .is_some_and(|workspace| workspace_matches_scope(scope, workspace))
}

fn foreign_workspace_record(process: ProcessRow, workspace: PathBuf) -> OrphanRecord {
    OrphanRecord {
        kind: "coordinator_process",
        pid: Some(Pid::new(process.pid)),
        session: None,
        tmux_socket: None,
        workspace: Some(workspace),
        reason: OrphanReason::WorkspaceAlive,
        command: Some(process.command),
        action: "none",
    }
}

pub fn orphan_gate_json(workspace: &Path, fix: bool, confirm: bool) -> Result<Value, CliError> {
    if fix && !confirm {
        return Ok(json!({
            "ok": false,
            "gate": "orphans",
            "status": "refused",
            "reason": "fix_requires_confirm",
            "action": "re-run with --gate orphans --fix --confirm",
        }));
    }
    let scope = OrphanScanScope::current_workspace(workspace);
    let report = scan_orphans_bounded(&scope);
    if report.orphans.is_empty() {
        return Ok(with_ignored_foreign(
            json!({
                "ok": true,
                "gate": "orphans",
                "status": "passed",
                "scanned": report.scanned,
                "dry_run": !fix,
                "scanned_at": chrono::Utc::now().to_rfc3339(),
                "action_required": false,
                "fix": fix,
                "orphans": [],
            }),
            &report,
        ));
    }
    if fix {
        return fix_orphans(&scope, report);
    }
    Ok(with_ignored_foreign(
        json!({
            "ok": false,
            "gate": "orphans",
            "status": "failed",
            "scanned": report.scanned,
            "dry_run": true,
            "scanned_at": chrono::Utc::now().to_rfc3339(),
            "action_required": true,
            "fix": false,
            "orphans": orphan_values(&report.orphans),
        }),
        &report,
    ))
}

pub fn cleanup_orphans_json(workspace: &Path, confirm: bool) -> Result<Value, CliError> {
    let scope = OrphanScanScope::current_workspace(workspace);
    let report = scan_orphans_bounded(&scope);
    if confirm {
        if report.orphans.is_empty() {
            return Ok(with_ignored_foreign(
                json!({
                    "ok": true,
                    "scanned": report.scanned,
                    "orphans": [],
                    "dry_run": false,
                    "scanned_at": chrono::Utc::now().to_rfc3339(),
                    "killed": [],
                    "failed": [],
                }),
                &report,
            ));
        }
        return cleanup_confirmed(&scope, report);
    }
    Ok(with_ignored_foreign(
        json!({
            "ok": true,
            "scanned": report.scanned,
            "orphans": orphan_values(&report.orphans),
            "dry_run": true,
            "scanned_at": chrono::Utc::now().to_rfc3339(),
            "action_required": "re-run with --confirm to send SIGTERM",
        }),
        &report,
    ))
}



fn fix_orphans(scope: &OrphanScanScope, report: ScanReport) -> Result<Value, CliError> {
    let cleanup = cleanup_report(report, scope);
    let residual = scan_orphans(scope);
    Ok(with_ignored_foreign(
        json!({
            "ok": residual.orphans.is_empty() && cleanup.failed.is_empty(),
            "gate": "orphans",
            "status": if residual.orphans.is_empty() && cleanup.failed.is_empty() { "fixed" } else { "failed" },
            "scanned": cleanup.scanned,
            "dry_run": false,
            "scanned_at": chrono::Utc::now().to_rfc3339(),
            "action_required": !residual.orphans.is_empty() || !cleanup.failed.is_empty(),
            "fix": true,
            "orphans": orphan_values(&residual.orphans),
            "killed": cleanup.killed,
            "failed": cleanup.failed,
        }),
        &residual,
    ))
}

fn cleanup_confirmed(scope: &OrphanScanScope, report: ScanReport) -> Result<Value, CliError> {
    let cleanup = cleanup_report(report, scope);
    let residual = scan_orphans(scope);
    Ok(with_ignored_foreign(
        json!({
            "ok": residual.orphans.is_empty() && cleanup.failed.is_empty(),
            "scanned": cleanup.scanned,
            "orphans": orphan_values(&residual.orphans),
            "dry_run": false,
            "scanned_at": chrono::Utc::now().to_rfc3339(),
            "killed": cleanup.killed,
            "failed": cleanup.failed,
        }),
        &residual,
    ))
}

struct CleanupReport {
    scanned: usize,
    killed: Vec<Value>,
    failed: Vec<Value>,
}

fn cleanup_report(report: ScanReport, scope: &OrphanScanScope) -> CleanupReport {
    let mut protected = protected_pids();
    protected.extend(&report.leader_pids);
    let mut killed = Vec::new();
    let mut failed = Vec::new();
    for orphan in &report.orphans {
        if matches!(orphan.reason, OrphanReason::Unowned) || !assert_current_workspace_orphan(orphan, scope) {
            failed.push(orphan_value(orphan, "skipped"));
            continue;
        }
        if let Some(pid) = orphan.pid {
            if protected.contains(&pid.get()) {
                failed.push(orphan_value(orphan, "skipped"));
                continue;
            }
            let workspace = scope.workspace();
            let root = pid.get();
            let owns_root = || match orphan.kind {
                "coordinator_metadata" => crate::platform::argv::names_workspace_coordinator(root, workspace),
                "submit_runtime" => crate::platform::argv::argv_tokens(root).is_some_and(|tokens|
                    crate::station::agenda::registered_submit_runtime(workspace, root, &tokens) == Some(false)),
                "coordinator_process" | "provider_process" | "mcp_process" => crate::platform::argv::argv_tokens(root)
                    .is_some_and(|tokens| crate::platform::argv::argv_names_workspace(&tokens, workspace)),
                _ => false,
            };
            match crate::platform::reaper::verified_tree(root, workspace, "doctor.orphans.pid",
                "workspace argv + pinned descendants", owns_root, |child| !protected.contains(&child), proven_absent) {
                Some(report) if report.audit_failed => failed.push(orphan_value(orphan, "failed")),
                None if proven_absent(root) => killed.push(orphan_value(orphan, "killed")),
                None => failed.push(orphan_value(orphan, "skipped")),
                Some(report) if !report.skipped.is_empty() => failed.push(orphan_value(orphan, "skipped")),
                Some(report) if report.survivors.is_empty() => killed.push(orphan_value(orphan, "killed")),
                Some(_) => failed.push(orphan_value(orphan, "failed")),
            }
            continue;
        }
        if kill_tmux_session(orphan, scope.workspace()) {
            killed.push(orphan_value(orphan, "killed"));
        } else {
            failed.push(orphan_value(orphan, "failed"));
        }
    }
    CleanupReport {
        scanned: report.scanned,
        killed,
        failed,
    }
}

fn scan_orphans(scope: &OrphanScanScope) -> ScanReport {
    let mut protected = protected_pids();
    let mut scanned = 0;
    let mut orphans = Vec::new();
    let mut ignored_foreign = Vec::new();
    let state = crate::state::persist::load_runtime_state_without_migrations(scope.workspace())
        .unwrap_or(Value::Null);
    let teams: Vec<_> = match state["teams"].as_object() {
        Some(teams) if !teams.is_empty() => teams.values().collect(),
        _ => vec![&state],
    };
    let parents = ProcessTable::sample_query(TableQuery::Parents);
    let (socket, panes, leader_sessions, leader_pids) = leader_ownership(scope, &teams, &parents);
    protected.extend(&leader_pids);
    let live: Vec<_> = teams.into_iter().filter(|team|
        crate::state::projection::team_is_alive_candidate(team)).collect();
    let mut owned_pids = BTreeSet::new();
    for team in &live {
        for row in team["agents"].as_object().into_iter().flat_map(|agents| agents.values()) {
            if row["status"] == "stopped" { continue; }
            for key in ["pid", "pane_pid", "provider_pid", "process_id", "child_pid"] {
                if let Some(pid) = crate::lifecycle::reaper::value_u32(&row[key]) {
                    if !crate::lifecycle::carrier::observe(row, pid).state.gone() {
                        owned_pids.extend(crate::platform::process_table::process_tree_from_table(pid, &parents));
                    }
                }
            }
        }
    }
    let commands = ProcessTable::sample_query(TableQuery::Commands);
    for process in commands.iter().filter(|row| is_team_agent_coordinator_command(&row.command)).cloned() {
        if protected.contains(&process.pid) {
            continue;
        }
        scanned += 1;
        let Some(workspace) = parse_workspace_arg(&process.command) else {
            continue;
        };
        if !workspace_matches_scope(scope, &workspace) {
            ignored_foreign.push(foreign_workspace_record(process, workspace));
            continue;
        }
        if let Some(reason) = classify_workspace_orphan(&workspace, Pid::new(process.pid)) {
            orphans.push(OrphanRecord {
                kind: "coordinator_process",
                pid: Some(Pid::new(process.pid)),
                session: None,
                tmux_socket: None,
                workspace: Some(workspace),
                reason,
                command: Some(process.command),
                action: "would_kill",
            });
        }
    }
    if let Some(orphan) = coordinator_pid_file_orphans(scope, !live.is_empty(), &owned_pids)
        .filter(|record| record.pid.is_none_or(|pid| !leader_pids.contains(&pid.get()))) {
        scanned += 1;
        orphans.push(orphan);
    }
    for orphan in tmux_session_orphans(scope, &live, &socket, panes, &leader_sessions) {
        scanned += 1;
        orphans.push(orphan);
    }
    for orphan in provider_mcp_process_orphans(scope, commands, &protected, &owned_pids) {
        scanned += 1;
        orphans.push(orphan);
    }
    ScanReport {
        scanned,
        leader_pids,
        orphans,
        ignored_foreign,
    }
}

fn coordinator_pid_file_orphans(scope: &OrphanScanScope, has_live_team: bool, owned: &BTreeSet<u32>) -> Option<OrphanRecord> {
    let workspace = scope.workspace();
    let pid = read_pid_file(&crate::model::paths::runtime_dir(workspace).join("coordinator.pid"))?;
    let metadata = read_coordinator_metadata(&WorkspacePath::new(workspace.to_path_buf()));
    let reason = if let Some(hint) = ephemeral_workspace_hint(workspace) {
        if pid_is_running(pid).ok() != Some(true) {
            OrphanReason::PidNotRunning
        } else if metadata.is_some() && !coordinator_metadata_ok(metadata.as_ref(), pid) {
            OrphanReason::MetadataMismatch
        } else {
            OrphanReason::EphemeralTempdirPattern { hint }
        }
    } else if owned.contains(&pid.get()) || (has_live_team
        && crate::platform::argv::names_workspace_coordinator(pid.get(), workspace)) {
        return None;
    } else {
        OrphanReason::Unowned
    };
    Some(OrphanRecord {
        kind: "coordinator_metadata", pid: Some(pid), session: None, tmux_socket: None,
        workspace: Some(workspace.to_owned()), command: None,
        action: if matches!(reason, OrphanReason::Unowned) { "report" } else { "would_kill" },
        reason,
    })
}

fn leader_ownership(
    scope: &OrphanScanScope, teams: &[&Value], parents: &ProcessTable,
) -> (String, Vec<crate::transport::PaneInfo>, BTreeSet<String>, BTreeSet<u32>) {
    let socket = crate::tmux_backend::socket_name_for_workspace(scope.workspace());
    let registry = crate::leader::registry::snapshots();
    let records = teams.iter().flat_map(|team| [&team["leader_receiver"], &team["team_owner"]])
        .chain(registry.iter().filter(|entry| workspace_matches_scope(scope, &entry.workspace))
            .map(|entry| &entry.channel));
    let mut by_endpoint = BTreeMap::<&str, Vec<&Value>>::new();
    by_endpoint.entry(&socket).or_default();
    let mut owned_pids = BTreeSet::new();
    for record in records {
        #[cfg(unix)]
        if record.get("host").is_some() {
            use crate::leader::start::rpc::process;
            if let Some(pid) = process::pid(record).filter(|_| process::alive(record) == Some(true)) {
                owned_pids.extend(crate::platform::process_table::process_tree_from_table(
                    pid, parents,
                ));
            }
        }
        if let Some(endpoint) = record["tmux_socket"].as_str().or(record["tmux_endpoint"].as_str())
            .filter(|s| !s.is_empty() && record["pane_birth_identity"].is_string()) {
            let key = if crate::topology::same_endpoint(endpoint, &socket) { &socket } else { endpoint };
            by_endpoint.entry(key).or_default().push(record);
        }
    }
    let mut sessions = BTreeSet::new();
    let mut local = Vec::new();
    for (endpoint, anchors) in by_endpoint {
        let panes = crate::transport_factory::tmux_endpoint_transport(endpoint).list_targets().unwrap_or_default();
        for pane in &panes {
            if anchors.iter().any(|record| crate::topology::live_leader_anchor(record, endpoint, pane)) {
                if let Some(pid) = pane.pane_pid {
                    owned_pids.extend(crate::platform::process_table::process_tree_from_table(pid, parents));
                }
                if endpoint == socket { sessions.insert(pane.session.as_str().to_owned()); }
            }
        }
        if endpoint == socket { local = panes; }
    }
    (socket, local, sessions, owned_pids)
}

fn tmux_session_orphans(scope: &OrphanScanScope, live: &[&Value], socket: &str,
    panes: Vec<crate::transport::PaneInfo>, leader_sessions: &BTreeSet<String>) -> Vec<OrphanRecord> {
    panes.into_iter().filter_map(|pane| {
        let session = pane.session.as_str();
        let workspace = pane.current_path?;
        if leader_sessions.contains(session) || !workspace_matches_scope(scope, &workspace) { return None; }
        let reason = match classify_workspace_without_pid(&workspace) {
            Some(reason) => reason,
            None if live.iter().any(|team| team["session_name"] == session
                && team["tmux_socket"].as_str().or(team["tmux_endpoint"].as_str())
                    .is_none_or(|endpoint| crate::topology::same_endpoint(endpoint, socket))) => return None,
            None => OrphanReason::Unowned,
        };
        Some(OrphanRecord {
            kind: "tmux_session", pid: None, session: Some(session.to_owned()),
            tmux_socket: Some(socket.to_owned()), workspace: Some(workspace),
            action: if matches!(reason, OrphanReason::Unowned) { "report" } else { "would_kill" },
            reason, command: pane.current_command,
        })
    }).collect()
}

fn provider_mcp_process_orphans(scope: &OrphanScanScope, commands: ProcessTable,
    protected: &BTreeSet<u32>, owned: &BTreeSet<u32>) -> Vec<OrphanRecord> {
    commands.into_rows().into_iter()
        .filter(|row| !protected.contains(&row.pid) && (is_provider_or_mcp_workspace_command(&row.command)
            || row.command.contains(" __node-return --workspace ")
            || row.command.contains(" submit-owner --workspace ") || row.command.contains(" submit-executor --workspace ")))
        .filter_map(|process| {
            let argv = crate::platform::argv::argv_tokens(process.pid);
            if let Some(registered) = argv.as_deref().and_then(|args|
                crate::cli::registered_node_return(scope.workspace(), process.pid, args))
            {
                return (!registered).then(|| OrphanRecord {
                    kind: "node_return", pid: Some(Pid::new(process.pid)), session: None,
                    tmux_socket: None, workspace: Some(scope.workspace().to_owned()),
                    command: Some(process.command), action: "report", reason: OrphanReason::Unowned,
                });
            }
            let submit = argv.as_deref().and_then(|args|
                crate::station::agenda::registered_submit_runtime(scope.workspace(), process.pid, args));
            if submit == Some(true) || (submit.is_none() && !is_provider_or_mcp_workspace_command(&process.command)) {
                return None;
            }
            let direct = argv.as_ref().is_some_and(|tokens| {
                crate::platform::argv::argv_names_workspace(tokens, scope.workspace())
                    // A process title in argv[0] may carry the complete MCP command.
                    // Later argv entries aren't part of its workspace path.
                    || tokens.first().and_then(|title| parse_workspace_arg(title))
                        .is_some_and(|path| workspace_matches_scope(scope, &path))
            });
            let embedded = process.command.split_once("--mcp-config ").and_then(|(_, tail)|
                serde_json::Deserializer::from_str(tail.trim_start()).into_iter::<Value>().next()?.ok()
            ).is_some_and(|config| config["mcpServers"].as_object().is_some_and(|servers|
                servers.values().any(|server| server["env"]["TEAM_AGENT_WORKSPACE"].as_str()
                    .is_some_and(|path| workspace_matches_scope(scope, Path::new(path))))));
            if !direct && !embedded && !parse_workspace_arg(&process.command)
                .is_some_and(|path| workspace_matches_scope(scope, &path)) { return None; }
            let reason = match classify_workspace_without_pid(scope.workspace()) {
                Some(reason) => reason,
                None if owned.contains(&process.pid) => return None,
                None => OrphanReason::Unowned,
            };
            Some(OrphanRecord {
                kind: if submit.is_some() { "submit_runtime" } else if process.command.contains("mcp-server") && !process.command.contains("--mcp-config") {
                    "mcp_process"
                } else { "provider_process" },
                pid: Some(Pid::new(process.pid)), session: None, tmux_socket: None,
                workspace: Some(scope.workspace().to_owned()), command: Some(process.command),
                action: if matches!(reason, OrphanReason::Unowned) { "report" } else { "would_kill" },
                reason,
            })
        }).collect()
}

fn scan_orphans_bounded(scope: &OrphanScanScope) -> ScanReport {
    let deadline = Instant::now() + Duration::from_millis(800);
    let mut scanned = 0;
    let mut leader_pids = BTreeSet::new();
    let mut by_key = BTreeMap::new();
    let mut foreign_by_key = BTreeMap::new();
    loop {
        let report = scan_orphans(scope);
        scanned = scanned.max(report.scanned);
        leader_pids.extend(report.leader_pids);
        for orphan in report.orphans {
            by_key.insert(orphan_key(&orphan), orphan);
        }
        for orphan in report.ignored_foreign {
            foreign_by_key.insert(orphan_key(&orphan), orphan);
        }
        if !by_key.is_empty() || Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    ScanReport {
        scanned,
        leader_pids,
        orphans: by_key.into_values().collect(),
        ignored_foreign: foreign_by_key.into_values().collect(),
    }
}

fn orphan_key(orphan: &OrphanRecord) -> String {
    if let Some(pid) = orphan.pid {
        return format!("pid:{pid}");
    }
    if let Some(session) = &orphan.session {
        return format!(
            "session:{}:{session}",
            orphan.tmux_socket.as_deref().unwrap_or("default")
        );
    }
    orphan.kind.to_string()
}

fn is_team_agent_coordinator_command(command: &str) -> bool {
    command.contains("team-agent")
        && command.contains("coordinator")
        && command.contains("--workspace")
}

fn is_provider_or_mcp_workspace_command(command: &str) -> bool {
    command.contains("--workspace")
        && (command.contains("mcp-server")
            || command.starts_with("codex ") || command.starts_with("claude ")
            || command.contains("/codex ") || command.contains("/claude ")
            || command.contains(" codex ")
            || command.ends_with(" codex")
            || command.contains(" claude ")
            || command.ends_with(" claude")
            || command.contains("claude-code")
            || command.contains("fake-worker"))
}

fn parse_workspace_arg(command: &str) -> Option<PathBuf> {
    for (start, _) in command.match_indices("--workspace") {
        let boundary_before = start == 0
            || command
                .get(..start)
                .and_then(|prefix| prefix.chars().next_back())
                .is_some_and(char::is_whitespace);
        if !boundary_before {
            continue;
        }
        let after = &command[start + "--workspace".len()..];
        if let Some(value) = after.strip_prefix('=') {
            return parse_workspace_value(value);
        }
        if after.chars().next().is_some_and(char::is_whitespace) {
            return parse_workspace_value(after);
        }
    }
    None
}

fn parse_workspace_value(value: &str) -> Option<PathBuf> {
    let value = value.trim_start();
    if value.is_empty() {
        return None;
    }
    let value = value
        .split_once(" --")
        .map(|(workspace, _)| workspace)
        .unwrap_or(value)
        .trim_end();
    if value.is_empty() {
        None
    } else {
        Some(PathBuf::from(value))
    }
}

fn classify_workspace_orphan(workspace: &Path, pid: Pid) -> Option<OrphanReason> {
    if !workspace.is_absolute() {
        return None;
    }
    if let Some(hint) = ephemeral_workspace_hint(workspace) {
        return Some(OrphanReason::EphemeralTempdirPattern { hint });
    }
    if !workspace.exists() {
        return Some(OrphanReason::WorkspacePathMissing);
    }
    let workspace_path = WorkspacePath::new(workspace.to_path_buf());
    let metadata = read_coordinator_metadata(&workspace_path);
    if coordinator_process_metadata_mismatch(metadata.as_ref(), pid) {
        return Some(OrphanReason::MetadataMismatch);
    }
    if pid_is_running(pid).ok() == Some(false) {
        return Some(OrphanReason::PidNotRunning);
    }
    None
}

fn coordinator_process_metadata_mismatch(metadata: Option<&CoordinatorMetadata>, pid: Pid) -> bool {
    let Some(metadata) = metadata else {
        return false;
    };
    metadata.pid != pid
        || metadata.protocol_version != PROTOCOL_VERSION
        || metadata.message_store_schema_version != crate::db::schema::SCHEMA_VERSION
}

fn classify_workspace_without_pid(workspace: &Path) -> Option<OrphanReason> {
    if !workspace.is_absolute() {
        return None;
    }
    if let Some(hint) = ephemeral_workspace_hint(workspace) {
        return Some(OrphanReason::EphemeralTempdirPattern { hint });
    }
    if !workspace.exists() {
        return Some(OrphanReason::WorkspacePathMissing);
    }
    None
}

fn ephemeral_workspace_hint(workspace: &Path) -> Option<String> {
    let text = workspace.to_string_lossy();
    let patterns = ["ta_doctor_comms_orphans-", "team-agent-watcher-dedupe"];
    patterns
        .iter()
        .find(|pattern| text.contains(**pattern))
        .map(|pattern| (*pattern).to_string())
}

fn protected_pids() -> BTreeSet<u32> {
    let mut protected = BTreeSet::new();
    let current = std::process::id();
    protected.insert(current);
    let parents: BTreeMap<_, _> = ProcessTable::sample_query(TableQuery::Parents)
        .iter().map(|row| (row.pid, row.ppid)).collect();
    let mut cursor = current;
    while let Some(parent) = parents.get(&cursor).copied() {
        if parent == 0 || !protected.insert(parent) {
            break;
        }
        cursor = parent;
    }
    protected
}

fn orphan_values(orphans: &[OrphanRecord]) -> Vec<Value> {
    orphans
        .iter()
        .map(|orphan| orphan_value(orphan, orphan.action))
        .collect()
}

fn with_ignored_foreign(mut value: Value, report: &ScanReport) -> Value {
    if !report.ignored_foreign.is_empty() {
        value["ignored_foreign"] = Value::Array(
            report
                .ignored_foreign
                .iter()
                .map(|orphan| orphan_value(orphan, "none"))
                .collect(),
        );
    }
    value
}

fn orphan_value(orphan: &OrphanRecord, action: &str) -> Value {
    let mut value = json!({
        "kind": orphan.kind,
        "reason": if action == "none" { "foreign_workspace" } else { reason_key(&orphan.reason) },
        "action": action,
    });
    if let Some(pid) = orphan.pid {
        value["pid"] = json!(pid.get());
    }
    if let Some(session) = &orphan.session {
        value["session"] = json!(session);
    }
    if let Some(socket) = &orphan.tmux_socket {
        value["tmux_socket"] = json!(socket);
    }
    if let Some(workspace) = &orphan.workspace {
        value["workspace"] = json!(workspace.to_string_lossy().to_string());
    }
    if let Some(command) = &orphan.command {
        value["command"] = json!(command);
    }
    if let OrphanReason::EphemeralTempdirPattern { hint } = &orphan.reason {
        value["hint"] = json!(hint);
    }
    value
}

fn kill_tmux_session(orphan: &OrphanRecord, audit_workspace: &Path) -> bool {
    let (Some(socket), Some(session)) = (&orphan.tmux_socket, &orphan.session) else {
        return false;
    };
    // Phase 1d Batch 6: factory tmux-socket-name helper. Explicit
    // tmux-only kill; conpty shim orphans are NOT routed here (design
    // §Batch 6).
    let transport = crate::transport_factory::tmux_socket_name_transport(socket);
    let targets = vec![session.clone()];
    if crate::kill_audit::pre_kill_audit(
        &crate::event_log::EventLog::new(audit_workspace),
        &transport,
        "diagnose.orphans.tmux_session",
        crate::kill_audit::KILL_SESSION,
        &targets,
    )
    .is_err()
    {
        return false;
    }
    transport
        .kill_session(&SessionName::new(session.clone()))
        .is_ok()
}

fn reason_key(reason: &OrphanReason) -> &'static str {
    match reason {
        OrphanReason::Unowned => "unowned",
        OrphanReason::WorkspacePathMissing => "workspace_path_missing",
        OrphanReason::EphemeralTempdirPattern { .. } => "ephemeral_tempdir_pattern",
        OrphanReason::WorkspaceAlive => "workspace_alive",
        OrphanReason::MetadataMismatch => "metadata_mismatch",
        OrphanReason::PidNotRunning => "pid_not_running",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_workspace_arg_keeps_trailing_path_with_spaces() {
        let command = "/tmp/team-agent coordinator --workspace /Volumes/projects/My Agent";

        assert_eq!(
            parse_workspace_arg(command),
            Some(PathBuf::from("/Volumes/projects/My Agent"))
        );
    }

    #[test]
    fn parse_workspace_arg_stops_at_next_flag() {
        let command = "/tmp/team-agent coordinator --workspace /tmp/My Agent --once";

        assert_eq!(
            parse_workspace_arg(command),
            Some(PathBuf::from("/tmp/My Agent"))
        );
    }

    #[test]
    fn parse_workspace_arg_supports_equals_form_with_spaces() {
        let command = "/tmp/team-agent coordinator --workspace=/tmp/My Agent --once";

        assert_eq!(
            parse_workspace_arg(command),
            Some(PathBuf::from("/tmp/My Agent"))
        );
    }

    #[test]
    fn process_orphan_metadata_ignores_binary_identity_rotation() {
        let metadata = CoordinatorMetadata {
            pid: Pid::new(123),
            protocol_version: PROTOCOL_VERSION,
            message_store_schema_version: crate::db::schema::SCHEMA_VERSION,
            binary_path: Some("/old/team-agent".to_string()),
            binary_version: Some("0.5.17".to_string()),
            source: crate::coordinator::MetadataSource::Boot,
            updated_at: "2026-07-09T00:00:00+00:00".to_string(),
        };

        assert!(
            !coordinator_process_metadata_mismatch(Some(&metadata), Pid::new(123)),
            "binary identity drift is a rotation signal, not orphan cleanup proof"
        );
    }
}
