//! Passive compatibility reporting and verified retirement of legacy coordinators.
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::process::Command;
use std::time::Duration;

use super::metadata::{
    coordinator_binary_identity_mismatch_reason, coordinator_binary_identity_relation,
    coordinator_wire_metadata_mismatch_reason, current_coordinator_binary_identity,
    read_coordinator_metadata,
};
use super::types::{
    CoordinatorHealthStatus, CoordinatorMetadata, CoordinatorMetadataMismatchReason, HealthReport,
    MetadataSource, Pid, SchemaHealth, StopError, StopOutcome, StopReport, WorkspacePath,
    PROTOCOL_VERSION,
};
use crate::platform::argv::names_workspace_coordinator;

/// Bounded upgrade cleanup, never a daemon startup. Normal station workspaces
/// take only the two path checks; existing shutdown retains its ownership fence.
pub fn retire_legacy_coordinator(workspace: &Path) -> Result<bool, String> {
    retire_legacy_coordinator_with_cleanup(workspace, true)
}

/// Status may retire a verified legacy writer, but never edits stale PID metadata.
pub fn retire_legacy_coordinator_for_status(workspace: &Path) -> Result<bool, String> {
    retire_legacy_coordinator_with_cleanup(workspace, false)
}

fn retire_legacy_coordinator_with_cleanup(
    workspace: &Path,
    cleanup_stale: bool,
) -> Result<bool, String> {
    let workspace = WorkspacePath::new(
        crate::model::paths::canonical_run_workspace(workspace)
            .unwrap_or_else(|_| workspace.to_path_buf()),
    );
    if !coordinator_pid_path(&workspace).exists() && !coordinator_meta_path(&workspace).exists() {
        return Ok(false);
    }
    if !cleanup_stale
        && !legacy_coordinator_value(workspace.as_path())
            .is_some_and(|value| value["metadata_ok"] == true)
    {
        return Ok(false);
    }
    let stale_files = [
        coordinator_pid_path(&workspace),
        coordinator_meta_path(&workspace),
    ]
    .map(|path| {
        let bytes = std::fs::read(&path).ok();
        (path, bytes)
    });
    let report = stop_coordinator(&workspace).map_err(|error| error.to_string())?;
    if matches!(report.status, StopOutcome::NotOwned) {
        // PID reuse is stale bookkeeping, not a reason to block current operations.
        // Never signal that process, or unlink a file replaced since inspection.
        if cleanup_stale {
            for (path, before) in stale_files {
                if before.is_some() && std::fs::read(&path).ok() == before {
                    let _ = remove_file_if_exists(&path);
                }
            }
        }
        return Ok(false);
    }
    if !report.ok {
        return Err(format!(
            "legacy coordinator retirement refused: {:?} (pid {:?})",
            report.status, report.pid
        ));
    }
    Ok(matches!(report.status, StopOutcome::Stopped))
}

/// Presence/ownership observation only: no SQL open, cleanup, or process signal.
pub fn legacy_coordinator_value(workspace: &Path) -> Option<serde_json::Value> {
    let workspace = WorkspacePath::new(
        crate::model::paths::canonical_run_workspace(workspace)
            .unwrap_or_else(|_| workspace.to_path_buf()),
    );
    let metadata = read_coordinator_metadata(&workspace);
    let pid = read_pid_file(&coordinator_pid_path(&workspace))
        .or_else(|| metadata.as_ref().map(|m| m.pid))?;
    if pid_is_running(pid).ok() != Some(true) {
        return None;
    }
    let owned = metadata.as_ref().is_some_and(|m| m.pid == pid)
        && names_workspace_coordinator(pid.get(), workspace.as_path());
    Some(serde_json::json!({
        "ok": false,
        "status": if owned { "legacy_running" } else { "legacy_pid_unverified" },
        "pid": pid.get(), "process_running": true, "metadata_ok": owned,
        "metadata_mismatch_reason": if owned { "legacy_coordinator_running" } else { "legacy_coordinator_identity_unverified" },
        "binary_path": metadata.as_ref().and_then(|m| m.binary_path.as_deref()),
        "binary_version": metadata.as_ref().and_then(|m| m.binary_version.as_deref()),
        "metadata": metadata,
        "action": if owned {
            "Run current-release team-agent status in this workspace to retire the legacy daemon; doctor is read-only."
        } else {
            "Verify the legacy PID metadata and workspace ownership; no process was stopped."
        }
    }))
}

/// Legacy full health inspection; station presence checks use the read-only
/// `legacy_coordinator_value` above and do not open the message database.
pub fn coordinator_health(workspace: &WorkspacePath) -> HealthReport {
    let schema = SchemaHealth {
        ok: true,
        schema_version: crate::db::schema::SCHEMA_VERSION,
        error: None,
        action: None,
    };
    let current_binary_identity = current_coordinator_binary_identity();
    let pid_path = coordinator_pid_path(workspace);
    let pid = read_pid_file(&pid_path);
    let status = match pid {
        Some(pid) => match pid_is_running(pid) {
            Ok(true) => CoordinatorHealthStatus::Running,
            Ok(false) | Err(_) => CoordinatorHealthStatus::Stale,
        },
        None if pid_path.exists() => CoordinatorHealthStatus::InvalidPid,
        None => CoordinatorHealthStatus::Missing,
    };
    let metadata = read_coordinator_metadata(workspace);
    let wire_metadata_mismatch = pid
        .map(|p| coordinator_wire_metadata_mismatch_reason(metadata.as_ref(), p))
        .unwrap_or(Some(CoordinatorMetadataMismatchReason::MetadataMissing));
    let binary_identity_mismatch =
        coordinator_binary_identity_mismatch_reason(metadata.as_ref(), &current_binary_identity);
    let wire_metadata_ok = wire_metadata_mismatch.is_none();
    let binary_identity_ok = binary_identity_mismatch.is_none();
    let metadata_mismatch = wire_metadata_mismatch.or(binary_identity_mismatch);
    let metadata_ok = wire_metadata_ok && binary_identity_ok;
    let process_running = matches!(status, CoordinatorHealthStatus::Running);
    let binary_identity_relation =
        coordinator_binary_identity_relation(metadata.as_ref(), &current_binary_identity);
    let service_available = process_running && wire_metadata_ok && schema.ok;
    HealthReport {
        ok: process_running && metadata_ok && schema.ok,
        status,
        pid,
        metadata,
        metadata_ok,
        process_running,
        wire_metadata_ok,
        binary_identity_ok,
        binary_identity_relation,
        service_available,
        metadata_mismatch_reason: metadata_mismatch.map(|reason| reason.as_str().to_string()),
        current_binary_identity,
        schema,
    }
}

/// Retire a proven legacy coordinator, failing closed if the signal audit cannot be written.
pub fn stop_coordinator(workspace: &WorkspacePath) -> Result<StopReport, StopError> {
    let pid_path = coordinator_pid_path(workspace);
    if !pid_path.exists() {
        let owned = read_coordinator_metadata(workspace)
            .map(|m| m.pid)
            .filter(|p| {
                p.get() != std::process::id()
                    && names_workspace_coordinator(p.get(), workspace.as_path())
            });
        let Some(pid) = owned else {
            return Ok(StopReport {
                ok: true,
                status: StopOutcome::Missing,
                pid: None,
            });
        };
        let report = retire_owned(pid, workspace.as_path());
        if report.ok {
            remove_file_if_exists(&coordinator_meta_path(workspace))?;
        }
        return Ok(report);
    }
    let Some(pid) = read_pid_file(&pid_path) else {
        remove_file_if_exists(&pid_path)?;
        remove_file_if_exists(&coordinator_meta_path(workspace))?;
        return Ok(StopReport {
            ok: true,
            status: StopOutcome::InvalidPidRemoved,
            pid: None,
        });
    };
    if pid_is_running(pid).ok() == Some(false) {
        remove_file_if_exists(&pid_path)?;
        remove_file_if_exists(&coordinator_meta_path(workspace))?;
        return Ok(StopReport {
            ok: true,
            status: StopOutcome::Missing,
            pid: Some(pid),
        });
    }
    let metadata_owned = read_coordinator_metadata(workspace)
        .as_ref()
        .is_some_and(|metadata| metadata.pid == pid);
    if !metadata_owned || !names_workspace_coordinator(pid.get(), workspace.as_path()) {
        return Ok(StopReport {
            ok: false,
            status: StopOutcome::NotOwned,
            pid: Some(pid),
        });
    }
    if pid.get() == std::process::id() {
        remove_file_if_exists(&pid_path)?;
        remove_file_if_exists(&coordinator_meta_path(workspace))?;
        return Ok(StopReport {
            ok: true,
            status: StopOutcome::Stopped,
            pid: Some(pid),
        });
    }
    let report = retire_owned(pid, workspace.as_path());
    if report.ok {
        remove_file_if_exists(&pid_path)?;
        remove_file_if_exists(&coordinator_meta_path(workspace))?;
    }
    Ok(report)
}

fn retire_owned(pid: Pid, workspace: &Path) -> StopReport {
    let owned = |p| names_workspace_coordinator(p, workspace);
    let completed = crate::platform::reaper::verified_tree(
        pid.get(),
        workspace,
        "coordinator.retire",
        "coordinator argv + workspace",
        || owned(pid.get()),
        owned,
    )
    .is_some_and(|r| !r.audit_failed && r.survivors.is_empty() && r.skipped.is_empty());
    StopReport {
        ok: completed,
        status: if completed {
            StopOutcome::Stopped
        } else {
            StopOutcome::KillFailed
        },
        pid: Some(pid),
    }
}
fn terminate_pid(pid: Pid) -> bool {
    // 0.5.x Windows portability Batch 3: routes signal delivery through
    // `platform::process::terminate_pid`. Unix keeps
    // SIGTERM → 5s grace → SIGKILL semantics byte-for-byte
    // (`SignalKind::TerminateGraceful` → SIGTERM,
    // `SignalKind::TerminateForce` → SIGKILL). Windows performs
    // `TerminateProcess` for both kinds; the `TerminationOutcome::ForceOnly`
    // return on the graceful call is what a future audit-event
    // emitter (CR C-6) will trigger `platform.terminate_force_only`
    // on. For this batch the return value is discarded, matching the
    // current inline `let _ = send_signal(...)` pattern.
    if pid_is_running(pid).ok() == Some(false) {
        return true;
    }
    let pids: Vec<_> = crate::platform::process_table::ProcessTable::parent_tree(pid.get())
        .unwrap_or_else(|_| vec![pid.get()])
        .into_iter()
        .map(Pid::new)
        .collect();
    for child in pids.iter().rev() {
        let _ = crate::platform::process::terminate_pid(
            child.get(),
            crate::platform::process::SignalKind::TerminateGraceful,
        );
    }
    if !wait_until_all_not_running(&pids, Duration::from_secs(5)) {
        for child in pids.iter().rev() {
            let _ = crate::platform::process::terminate_pid(
                child.get(),
                crate::platform::process::SignalKind::TerminateForce,
            );
        }
    }
    wait_until_all_not_running(&pids, Duration::from_secs(5))
}

/// Public wrapper for diagnostic cleanup paths that must reuse coordinator
/// shutdown's SIGTERM-then-SIGKILL semantics.
/// ---
/// purpose: 把 coordinator 停机用的「先温和后强制」终止语义暴露给诊断清理路径复用
/// params:
///   pid: 要终止的进程；只终止这棵进程树，不做名字匹配的批量清理
/// returns: 超时窗口内整棵树都不再存活为 true
/// ---
pub fn terminate_pid_tree(pid: Pid) -> bool {
    terminate_pid(pid)
}

fn wait_until_all_not_running(pids: &[Pid], timeout: Duration) -> bool {
    let start = std::time::Instant::now();
    loop {
        for pid in pids {
            reap_child_if_possible(*pid);
        }
        if pids
            .iter()
            .all(|pid| pid_is_running(*pid).ok() != Some(true))
        {
            return true;
        }
        if start.elapsed() >= timeout {
            return false;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn reap_child_if_possible(pid: Pid) {
    // Batch 3: routed through `platform::process`. Unix `waitpid
    // (WNOHANG)`; Windows no-op (no zombie model).
    crate::platform::process::reap_child_if_possible(pid.get());
}

// ===========================================================================
// metadata 身份原语(metadata.py)—— 自由函数面
// ===========================================================================

/// `pid_is_running`(`metadata.py:16-25`):`os.kill(pid, 0)` + `ps -o stat=` 查 zombie(Z* → 不算活)。
/// §10 fallible:进程探测 I/O 可失败 → Result。
///
/// 0.5.x Windows portability Batch 4: this function has UNIQUE
/// coordinator-metadata semantics — it treats `EPERM` as "not
/// running" (different from `platform::process::pid_liveness` which
/// treats `EPERM` as Live) because the coordinator only owns
/// processes it can signal, and uses `ps -o stat=` for zombie
/// detection. The `ps` shellout is Unix-only.
///
/// On Windows the coordinator-metadata identity check runs through
/// `platform::process::pid_liveness` instead (Windows has no zombie
/// state — a process is either Live or Dead — so the additional
/// `ps stat=` step has no analogue). This preserves the coordinator's
/// "am I the owner" check without silently reporting stale pids as
/// alive.
/// ---
/// purpose: 判断某 pid 是不是本 coordinator 还能拥有的活进程（Unix 实现）
/// params:
///   pid: 待判定进程号
/// returns: 存活且非僵尸为 true。语义与通用存活探针不同：signal 返回 EPERM 一律判 false，因为 coordinator 只认自己能发信号的进程；另用 ps 的 stat 排掉僵尸
/// errors: 除 EPERM/ESRCH 外的 signal 错误、以及 ps 探测失败时返回 io::Error
/// cfg: unix
/// ---
#[cfg(unix)]
pub fn pid_is_running(pid: Pid) -> Result<bool, std::io::Error> {
    let Ok(pid_t) = libc::pid_t::try_from(pid.get()) else {
        return Ok(false);
    };
    let signal_rc = unsafe { libc::kill(pid_t, 0) };
    if signal_rc != 0 {
        let err = std::io::Error::last_os_error();
        return match err.raw_os_error() {
            Some(libc::EPERM) | Some(libc::ESRCH) => Ok(false),
            _ => Err(err),
        };
    }
    let out = crate::os_probe::bounded_command_output_with_probe(
        Command::new("ps").args(["-p", &pid.to_string(), "-o", "stat="]),
        "ps_table",
        Some(pid.get()),
    )?;
    if !out.status.success() {
        return Ok(false);
    }
    let stat = String::from_utf8_lossy(&out.stdout).trim().to_string();
    Ok(!stat.is_empty() && !stat.starts_with('Z'))
}

/// Windows shim: no `ps stat=` zombie detection needed (Windows has
/// no zombie state — a process is either Live or Dead). Route through
/// `platform::process::pid_liveness` and map to bool. The EPERM
/// semantic ("we can't signal → treat as not running") maps to
/// Windows `ERROR_ACCESS_DENIED` which the platform layer already
/// treats as `Live`; so on Windows the coordinator sees a process
/// it can't query as still-running (safer than pretending it's gone
/// and losing the ownership handle).
/// ---
/// purpose: 判断某 pid 是不是本 coordinator 还能拥有的活进程（非 Unix 实现）
/// params:
///   pid: 待判定进程号
/// returns: 平台层报 Live 为 true，Dead 或 Unknown 均为 false。Windows 没有僵尸态，故不做 ps stat 那一步；平台层把拒绝访问算作 Live，于是查不动的进程仍被视为在跑
/// errors: 平台层存活查询失败时返回 io::Error
/// cfg: not(unix)
/// ---
#[cfg(not(unix))]
pub fn pid_is_running(pid: Pid) -> Result<bool, std::io::Error> {
    match crate::platform::process::pid_liveness(pid.get())? {
        crate::platform::process::ProcessLiveness::Live => Ok(true),
        crate::platform::process::ProcessLiveness::Dead => Ok(false),
        crate::platform::process::ProcessLiveness::Unknown { .. } => Ok(false),
    }
}

/// `write_coordinator_metadata`(`metadata.py:46-61`)。写 `coordinator.json`(pretty indent=2),
/// `updated_at = now(utc).isoformat()`。
/// ---
/// purpose: 落盘 coordinator.json，把当前 daemon 的身份三元与二进制身份记下来
/// params:
///   workspace: workspace 根
///   pid: 本次要记录的 daemon pid
///   source: 这份 metadata 是 daemon 自举时写的还是 CLI start 时写的
/// returns: 写成功返回 ()。协议版本与 schema 版本取自当前构建常量，updated_at 是写入时刻的 UTC
/// errors: 建目录、序列化或写文件失败时返回 io::Error
/// ---
pub fn write_coordinator_metadata(
    workspace: &WorkspacePath,
    pid: Pid,
    source: MetadataSource,
) -> Result<(), std::io::Error> {
    let path = coordinator_meta_path(workspace);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let metadata = CoordinatorMetadata {
        pid,
        protocol_version: PROTOCOL_VERSION,
        message_store_schema_version: crate::db::schema::SCHEMA_VERSION,
        binary_path: Some(current_coordinator_binary_identity().binary_path),
        binary_version: Some(crate::packaging::Version::current().as_str().to_string()),
        source,
        updated_at: chrono::Utc::now().to_rfc3339(),
    };
    let text = serde_json::to_string_pretty(&metadata).map_err(std::io::Error::other)?;
    std::fs::write(coordinator_meta_path(workspace), text)
}

pub(crate) fn read_pid_file(path: &Path) -> Option<Pid> {
    let raw = std::fs::read_to_string(path).ok()?;
    raw.trim().parse::<u32>().ok().map(Pid::new)
}

fn remove_file_if_exists(path: &Path) -> Result<(), std::io::Error> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

// ===========================================================================
// coordinator 路径(paths.py)
// ===========================================================================

/// `coordinator.pid` 路径(`paths.py:8`)= `runtime_dir(workspace)/coordinator.pid`。
/// ---
/// purpose: 给出 coordinator.pid 的位置
/// params:
///   workspace: workspace 根
/// returns: runtime 目录下的 coordinator.pid；只算路径，不保证文件存在
/// ---
pub fn coordinator_pid_path(workspace: &WorkspacePath) -> PathBuf {
    crate::model::paths::runtime_dir(workspace.as_path()).join("coordinator.pid")
}

/// `coordinator.json` 路径(`paths.py:12`)。
/// ---
/// purpose: 给出 coordinator.json 的位置
/// params:
///   workspace: workspace 根
/// returns: runtime 目录下的 coordinator.json；只算路径，不保证文件存在
/// ---
pub fn coordinator_meta_path(workspace: &WorkspacePath) -> PathBuf {
    crate::model::paths::runtime_dir(workspace.as_path()).join("coordinator.json")
}
