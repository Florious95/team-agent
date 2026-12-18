//! ---
//! purpose: 按 team + seat 隔离生命周期锁；批量操作在逐席执行时获取目标锁
//! contract:
//!   provides:
//!     - name: acquire_seat_lifecycle_lock
//!       what: 轮询抢锁，成功返回持有到 Drop 的 guard，超时返回 LifecycleLockTimeout
//!     - name: agent_lifecycle_lock_path
//!       what: 给出该 workspace 的锁文件路径
//!   depends:
//!     - crate::platform::file_lock
//!     - crate::event_log::EventLog
//!     - crate::model::paths
//! boundary:
//!   - 不锁 pane 输入通道，那是 pane_input_lock
//!   - 不做跨 workspace 互斥，锁作用域就是一个 workspace
//!   - 拿不到锁只超时报错，不强抢也不清理他人锁文件
//!   - 锁文件内容只作观测用，不作为持有权判据
//! maturity: wired
//! ---
use std::io::{Seek, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::lifecycle::types::LifecycleError;
use crate::model::ids::AgentId;

pub(crate) const AGENT_LIFECYCLE_LOCK_NAME: &str = "agent-lifecycle";
pub(crate) const LIFECYCLE_LOCK_TIMEOUT: Duration = Duration::from_secs(30);
pub(crate) const LIFECYCLE_LOCK_HELD_LONG: Duration = Duration::from_secs(5);

pub(crate) struct LifecycleLockRequest<'a> {
    pub workspace: &'a Path,
    pub operation: &'static str,
    pub team: Option<&'a str>,
    pub agent_id: Option<&'a AgentId>,
}

pub(crate) struct LifecycleLockGuard {
    _lock: Option<std::rc::Rc<crate::platform::entity_lock::EntityLock>>,
    _shared: Option<std::fs::File>,
}

/// Sends share the lifecycle fence; stop/start retain exclusive ownership.
/// Do not register shared ownership as an exclusive reentrant EntityLock.
pub(crate) fn acquire_seat_delivery_lock(request: LifecycleLockRequest<'_>) -> Result<LifecycleLockGuard, LifecycleError> {
    acquire_lifecycle_lock(request, LIFECYCLE_LOCK_TIMEOUT, LIFECYCLE_LOCK_HELD_LONG, true)
}

/// ---
/// purpose: 抢 workspace 级 agent-lifecycle 锁，默认 30 秒超时、5 秒起写 lock_held_long 事件
/// params:
///   request: 携带 workspace、操作名与可选 team/agent，仅用于锁元数据与事件
/// returns: 持有锁的 guard，Drop 时解锁
/// errors: 建目录或打开锁文件失败返回 StatePersist，等待超时返回 LifecycleLockTimeout
/// ---
pub(crate) fn acquire_seat_lifecycle_lock(
    request: LifecycleLockRequest<'_>,
) -> Result<LifecycleLockGuard, LifecycleError> {
    #[cfg(test)]
    if let Some((timeout, held_long)) = test_lifecycle_lock_deadline_override() {
        return acquire_agent_lifecycle_lock_with_deadlines(request, timeout, held_long);
    }
    acquire_agent_lifecycle_lock_with_deadlines(
        request,
        LIFECYCLE_LOCK_TIMEOUT,
        LIFECYCLE_LOCK_HELD_LONG,
    )
}

/// Recovery may need a second seat while the caller owns the first. Never wait
/// in the opposite lock order: a busy peer remains a typed, retryable refusal.
pub(crate) fn try_acquire_seat_lifecycle_lock(
    request: LifecycleLockRequest<'_>,
) -> Result<LifecycleLockGuard, LifecycleError> {
    acquire_agent_lifecycle_lock_with_deadlines(request, Duration::ZERO, Duration::ZERO)
}

/// ---
/// purpose: 以显式超时与告警阈值抢同一把锁，仅测试构建可见
/// params:
///   timeout: 放弃等待的上限
///   held_long: 超过它写一次 lock_held_long 事件
/// returns: 持有锁的 guard
/// errors: 同 acquire_seat_lifecycle_lock
/// ---
#[cfg(test)]
pub(crate) fn acquire_agent_lifecycle_lock_for_test(
    request: LifecycleLockRequest<'_>,
    timeout: Duration,
    held_long: Duration,
) -> Result<LifecycleLockGuard, LifecycleError> {
    acquire_agent_lifecycle_lock_with_deadlines(request, timeout, held_long)
}

#[cfg(test)]
thread_local! {
    static TEST_DEADLINE_OVERRIDE: std::cell::Cell<Option<(Duration, Duration)>> =
        const { std::cell::Cell::new(None) };
}

#[cfg(test)]
pub(crate) struct LifecycleLockDeadlineOverrideGuard {
    previous: Option<(Duration, Duration)>,
}

/// ---
/// purpose: 线程内改写默认锁超时与告警阈值，仅测试构建可见
/// returns: guard，Drop 时恢复上一次的取值
/// ---
#[cfg(test)]
pub(crate) fn override_agent_lifecycle_lock_deadlines_for_test(
    timeout: Duration,
    held_long: Duration,
) -> LifecycleLockDeadlineOverrideGuard {
    let previous = TEST_DEADLINE_OVERRIDE.with(|override_cell| {
        let previous = override_cell.get();
        override_cell.set(Some((timeout, held_long)));
        previous
    });
    LifecycleLockDeadlineOverrideGuard { previous }
}

#[cfg(test)]
fn test_lifecycle_lock_deadline_override() -> Option<(Duration, Duration)> {
    TEST_DEADLINE_OVERRIDE.with(std::cell::Cell::get)
}

#[cfg(test)]
impl Drop for LifecycleLockDeadlineOverrideGuard {
    fn drop(&mut self) {
        TEST_DEADLINE_OVERRIDE.with(|override_cell| override_cell.set(self.previous));
    }
}

fn acquire_agent_lifecycle_lock_with_deadlines(
    request: LifecycleLockRequest<'_>,
    timeout: Duration,
    held_long: Duration,
) -> Result<LifecycleLockGuard, LifecycleError> {
    acquire_lifecycle_lock(request, timeout, held_long, false)
}

fn acquire_lifecycle_lock(
    request: LifecycleLockRequest<'_>, timeout: Duration, held_long: Duration, shared: bool,
) -> Result<LifecycleLockGuard, LifecycleError> {
    // 0.5.x Windows portability Batch 2: migrated to
    // `crate::platform::file_lock::{try_lock_once_nonblocking, unlock}`
    // so the same polling loop + waiter file + 5s `lock_held_long`
    // event + 30s N38 timeout error shape works on both Unix (`flock`)
    // and Windows (`LockFileEx`). The Batch 0 non-Unix stub that
    // returned `lock_timeout_error` unconditionally is now gone —
    // Windows callers get real lock behavior. Byte-preserving on Unix:
    // the polling cadence, waiter file writes, `lock_held_long_event`
    // emission, and error shape are all unchanged relative to the
    // pre-Batch-2 unix branch.
    let Some(lock_path) = seat_lifecycle_lock_path(&request)? else {
        // A roster is not an exclusion domain. Batch callers lock each seat
        // at its physical operation, not the entire team or workspace.
        return Ok(LifecycleLockGuard { _lock: None, _shared: None });
    };
    if let Some(parent) = lock_path.parent() {
        crate::station::seat_store::private_dir(parent)
            .map_err(|e| LifecycleError::StatePersist(format!("create lifecycle lock dir: {e}")))?;
    }
    if let Some(lock) = crate::platform::entity_lock::EntityLock::current(&lock_path) {
        check_seat_manifest(&request)?;
        return Ok(LifecycleLockGuard { _lock: Some(lock), _shared: None });
    }
    let mut options = std::fs::OpenOptions::new();
    options.create(true).read(true).write(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    let mut file = options.open(&lock_path)
        .map_err(|e| LifecycleError::StatePersist(format!("open lifecycle lock: {e}")))?;
    let started = Instant::now();
    let mut long_event_written = false;
    let mut waiter = None;
    loop {
        let acquired = if shared {
            match file.try_lock_shared() {
                Ok(()) => Ok(true),
                Err(std::fs::TryLockError::WouldBlock) => Ok(false),
                Err(std::fs::TryLockError::Error(error)) => Err(error),
            }
        } else {
            crate::platform::file_lock::try_lock_once_nonblocking(&file)
        };
        match acquired {
            Ok(true) => {
                if shared {
                    check_seat_manifest(&request)?;
                    return Ok(LifecycleLockGuard { _lock: None, _shared: Some(file) });
                }
                if request.agent_id.is_some() {
                    write_lock_metadata(&mut file, &request, &lock_path)?;
                }
                let lock = crate::platform::entity_lock::EntityLock::acquired(&lock_path, file)
                    .map_err(|error| LifecycleError::StatePersist(error.to_string()))?;
                check_seat_manifest(&request)?;
                return Ok(LifecycleLockGuard { _lock: Some(lock), _shared: None });
            }
            Ok(false) => {}
            Err(e) => {
                return Err(LifecycleError::StatePersist(format!(
                    "lifecycle lock acquire io error at {}: {e}",
                    lock_path.display()
                )));
            }
        }
        let elapsed = started.elapsed();
        if request.agent_id.is_some() && waiter.is_none() {
            waiter = WaiterFile::create(&request, &lock_path).ok();
        }
        if let Some(waiter) = waiter.as_ref() {
            let _ = waiter.write(&request, elapsed);
        }
        if request.agent_id.is_some() && !long_event_written && elapsed >= held_long {
            let _ = write_lock_held_long_event(&request, &lock_path, elapsed, held_long, timeout);
            long_event_written = true;
        }
        if elapsed >= timeout {
            return Err(lock_timeout_error(&request, &lock_path, elapsed));
        }
        std::thread::sleep(std::cmp::min(
            Duration::from_millis(50),
            timeout.saturating_sub(elapsed),
        ));
    }
}


fn check_seat_manifest(request: &LifecycleLockRequest<'_>) -> Result<(), LifecycleError> {
    if let Some(agent) = request.agent_id {
        crate::station::projection::check_target(
            request.workspace, request.team.unwrap_or("default"), agent.as_str(),
        ).map_err(LifecycleError::StatePersist)?;
    }
    Ok(())
}

pub(crate) fn team_spec_lock(workspace: &Path, team: &str) -> Result<LifecycleLockGuard, LifecycleError> {
    acquire_seat_lifecycle_lock(team_spec_request(workspace, team))
}

fn team_spec_request<'a>(workspace: &'a Path, team: &'a str) -> LifecycleLockRequest<'a> {
    LifecycleLockRequest { workspace, team: Some(team), agent_id: None, operation: "team-spec" }
}

/// A bootstrap exposes a provisional roster before the last physical launch commits.
pub(crate) fn team_creation_guard(
    workspace: &Path, team: Option<&str>, validate: impl FnOnce() -> Result<(), LifecycleError>,
) -> Result<Option<LifecycleLockGuard>, LifecycleError> {
    let request = team_spec_request(workspace, team.unwrap_or("current"));
    let path = seat_lifecycle_lock_path(&request)?
        .ok_or_else(|| LifecycleError::StatePersist("team spec lock has no path".into()))?;
    let initialized = || crate::state::persist::runtime_state_path(workspace).is_file()
        && crate::state::selector::resolve_active_team_readonly(workspace, team, crate::state::selector::SelectorMode::RuntimeOnly)
            .is_ok_and(|selected| super::launch::surface_has_runtime_team(&selected.state, &selected.team_key));
    if !path.exists() {
        let needs_creation = if initialized() { Ok(false) } else { validate().map(|_| true) };
        // If a creator appeared during the read, wait before trusting even a refusal.
        if !path.exists() && !needs_creation? { return Ok(None); }
    }
    let guard = acquire_seat_lifecycle_lock(request)?;
    Ok((!initialized()).then_some(guard))
}

pub(crate) struct PublicationProbe(std::fs::File);

impl PublicationProbe {
    pub(crate) fn open(workspace: &Path, key: &str, agent: &str) -> Option<Self> {
        let path = seat_lifecycle_lock_path(&LifecycleLockRequest {
            workspace,
            team: Some(key),
            agent_id: Some(&AgentId::new(agent)),
            operation: "start-agent",
        })
        .ok()??;
        let mut options = std::fs::OpenOptions::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        let lock = options.read(true).open(path).ok()?;
        let launch: serde_json::Value = serde_json::from_reader(&lock).ok()?;
        (launch["team"] == key
            && launch["agent_id"] == agent
            && matches!(
                launch["operation"].as_str()?,
                "start-agent"
                    | "add-agent"
                    | "unified-start"
                    | "role-config"
                    | "restart"
                    | "reset-agent"
            ))
        .then_some(Self(lock))
    }

    pub(crate) fn publishing(&self) -> Option<bool> {
        match self.0.try_lock_shared() {
            Ok(()) => Some(false),
            Err(std::fs::TryLockError::WouldBlock) => Some(true),
            Err(_) => None,
        }
    }
}

fn seat_lifecycle_lock_path(request: &LifecycleLockRequest<'_>) -> Result<Option<PathBuf>, LifecycleError> {
    let file = match request.agent_id {
        Some(agent) => {
            crate::station::seat_store::component(agent.as_str()).map_err(LifecycleError::StatePersist)?;
            format!("seat.{}.lock", agent.as_str())
        }
        None if request.operation == "team-spec" => "team-spec.lock".to_owned(),
        None => return Ok(None),
    };
    let team = request.team.unwrap_or("default");
    crate::station::seat_store::component(team).map_err(LifecycleError::StatePersist)?;
    let workspace = request.workspace.canonicalize()
        .map_err(|error| LifecycleError::StatePersist(error.to_string()))?;
    Ok(Some(workspace.join(".team/station-v1").join(team)
        .join("locks").join(file)))
}

fn write_lock_metadata(
    file: &mut std::fs::File,
    request: &LifecycleLockRequest<'_>,
    lock_path: &Path,
) -> Result<(), LifecycleError> {
    let metadata = serde_json::json!({
        "v": 1,
        "kind": "seat_lock",
        "lock_name": AGENT_LIFECYCLE_LOCK_NAME,
        "pid": std::process::id(),
        "operation": request.operation,
        "team": request.team,
        "agent_id": request.agent_id.map(AgentId::as_str),
        "workspace": request.workspace.display().to_string(),
        "lock_path": lock_path.display().to_string(),
        "acquired_at": chrono::Utc::now().to_rfc3339(),
    });
    let mut bytes = serde_json::to_vec(&metadata).map_err(|e| {
        LifecycleError::StatePersist(format!("encode lifecycle lock metadata: {e}"))
    })?;
    bytes.push(b'\n');
    file.set_len(0)
        .map_err(|e| LifecycleError::StatePersist(format!("truncate lifecycle lock: {e}")))?;
    file.seek(std::io::SeekFrom::Start(0))
        .map_err(|e| LifecycleError::StatePersist(format!("seek lifecycle lock: {e}")))?;
    file.write_all(&bytes)
        .map_err(|e| LifecycleError::StatePersist(format!("write lifecycle lock metadata: {e}")))?;
    Ok(())
}

fn lock_timeout_error(
    request: &LifecycleLockRequest<'_>,
    lock_path: &Path,
    elapsed: Duration,
) -> LifecycleError {
    LifecycleError::LifecycleLockTimeout {
        lock_path: lock_path.to_path_buf(),
        log_path: crate::model::paths::logs_dir(request.workspace).join("events.jsonl"),
        operation: request.operation.to_string(),
        waited_ms: elapsed.as_millis(),
    }
}

fn write_lock_held_long_event(
    request: &LifecycleLockRequest<'_>,
    lock_path: &Path,
    elapsed: Duration,
    held_long: Duration,
    timeout: Duration,
) -> Result<(), crate::event_log::EventLogError> {
    let holder = read_holder(lock_path);
    let holder_duration_ms = holder_duration_ms(holder.as_ref());
    crate::event_log::EventLog::new(request.workspace).write(
        "lifecycle.lock_held_long",
        serde_json::json!({
            "lock_name": AGENT_LIFECYCLE_LOCK_NAME,
            "lock_path": lock_path.display().to_string(),
            "workspace": request.workspace.display().to_string(),
            "operation": request.operation,
            "team": request.team,
            "agent_id": request.agent_id.map(AgentId::as_str),
            "waited_ms": elapsed.as_millis(),
            "threshold_ms": held_long.as_millis(),
            "timeout_ms": timeout.as_millis(),
            "holder": holder,
            "holder_duration_ms": holder_duration_ms,
            "blocked_queue_len": blocked_queue_len(request.workspace),
        }),
    )?;
    Ok(())
}

fn read_holder(lock_path: &Path) -> Option<serde_json::Value> {
    let text = std::fs::read_to_string(lock_path).ok()?;
    let value = serde_json::from_str::<serde_json::Value>(&text).ok()?;
    Some(serde_json::json!({
        "pid": value.get("pid").cloned().unwrap_or(serde_json::Value::Null),
        "operation": value.get("operation").cloned().unwrap_or(serde_json::Value::Null),
        "team": value.get("team").cloned().unwrap_or(serde_json::Value::Null),
        "agent_id": value.get("agent_id").cloned().unwrap_or(serde_json::Value::Null),
        "acquired_at": value.get("acquired_at").cloned().unwrap_or(serde_json::Value::Null),
    }))
}

fn holder_duration_ms(holder: Option<&serde_json::Value>) -> Option<u128> {
    let acquired_at = holder?
        .get("acquired_at")
        .and_then(serde_json::Value::as_str)?;
    let acquired_at = chrono::DateTime::parse_from_rfc3339(acquired_at).ok()?;
    let elapsed = chrono::Utc::now().signed_duration_since(acquired_at.with_timezone(&chrono::Utc));
    elapsed.to_std().ok().map(|d| d.as_millis())
}

fn waiter_dir(workspace: &Path) -> PathBuf {
    crate::model::paths::runtime_dir(workspace).join(format!("{AGENT_LIFECYCLE_LOCK_NAME}.waiters"))
}

fn blocked_queue_len(workspace: &Path) -> Option<usize> {
    std::fs::read_dir(waiter_dir(workspace))
        .ok()
        .map(|entries| entries.filter(|entry| entry.is_ok()).count())
}

struct WaiterFile {
    path: PathBuf,
    lock_path: PathBuf,
}

impl WaiterFile {
    fn create(request: &LifecycleLockRequest<'_>, lock_path: &Path) -> std::io::Result<Self> {
        let dir = waiter_dir(request.workspace);
        std::fs::create_dir_all(&dir)?;
        let path = dir.join(format!("{}.json", std::process::id()));
        let file = Self { path, lock_path: lock_path.to_path_buf() };
        file.write_with_lock(request, lock_path, Duration::from_millis(0))?;
        Ok(file)
    }

    fn write(&self, request: &LifecycleLockRequest<'_>, elapsed: Duration) -> std::io::Result<()> {
        self.write_with_lock(
            request,
            &self.lock_path,
            elapsed,
        )
    }

    fn write_with_lock(
        &self,
        request: &LifecycleLockRequest<'_>,
        lock_path: &Path,
        elapsed: Duration,
    ) -> std::io::Result<()> {
        let payload = serde_json::json!({
            "pid": std::process::id(),
            "operation": request.operation,
            "team": request.team,
            "agent_id": request.agent_id.map(AgentId::as_str),
            "workspace": request.workspace.display().to_string(),
            "lock_path": lock_path.display().to_string(),
            "waited_ms": elapsed.as_millis(),
            "updated_at": chrono::Utc::now().to_rfc3339(),
        });
        let bytes = serde_json::to_vec(&payload).map_err(std::io::Error::other)?;
        std::fs::write(&self.path, bytes)
    }
}

impl Drop for WaiterFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}
