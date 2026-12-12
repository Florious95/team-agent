//!
//! state.json 持久化(bug-084 韧性;真相源 `state.py:save_runtime_state` + `_self_heal_runtime_state`
//! + `runtime.py:_runtime_lock`)。
//!
//! 流程(逐条对齐 bug_084_085_contract.md):
//! 1. An unchanged state may skip save using the last document fingerprint, without retaining its tree.
//! 2. `_runtime_lock(workspace, "state-save", timeout=2.0)` 串行化(flock;state-save 不发锁事件)。
//! 3. 原子 `tmp -> rename(tmp, state.json)`;payload = `json.dumps(indent=2, ensure_ascii=False)`(无尾换行)。
//! 4. EACCES/EPERM/EBUSY/PermissionError → 有界退避重试 delays=[0.05,0.2,0.5](4 次尝试);
//!    ENOSPC 等不重试,直接 raise。
//! 5. 重试耗尽且仍 retryable → self-heal:写 heal-tmp → rename(原 state→backup) → rename(heal-tmp→state);
//!    **绝不 in-place truncate**。self-heal 也失败 → 还原 backup(若已建)+ 原 state 仍可见 + raise。
//! 6. 事件:save_retry(每次重试)/ self_healed(成功)/ save_failed(最终失败)/ self_heal_restore_failed。
//! 7. MUST-NOT-13:全程零 provider/network 调用。
//!
//! **已知字节边界(同 event_log,实测 state 不出现;state-rich.json 3471B 字节对拍 PASS)**:
//! `<1e-4` 指数浮点 / `>2^53` 大整数经 serde_json 会漂移;state 字段实测为小整数/字符串/bool/嵌套。
//!
//! **load 迁移(本 slice 接入)**:`load_runtime_state` 现复刻 Python 全链——
//! `normalize_agent_session_state`(SESSION_STATE_FIELDS 补 None)→ `_migrate_state_identity`
//! (`identity::migrate_state_identity`,补 leader_session_uuid)→ `_migrate_active_team_key`
//! (seed active 指针);任一改动 → `save_runtime_state` 回写。

use std::collections::{BTreeSet, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::event_log::EventLog;
use crate::model::paths::runtime_dir;
use crate::state::identity::{migrate_state_identity, SystemEnv};
use crate::state::json_truthy;
use crate::state::projection::{team_state_key, CURRENT_TEAM_ALIAS};
use crate::state::StateError;

/// `state.py:26-29`:agent session-state 归一字段(setdefault None)。
const SESSION_STATE_FIELDS: [&str; 6] = [
    "session_id",
    "rollout_path",
    "captured_at",
    "captured_via",
    "attribution_confidence",
    "spawn_cwd",
];
const LIVE_TOPOLOGY_FIELDS: [&str; 6] =
    ["pane_id", "pane_pid", "pane_birth_identity", "window", "spawned_at", "spawn_epoch"];
const ROSTER_STUB_ALLOWLIST: [&str; 17] = [
    "agent_id",
    "provider",
    "auth_mode",
    "role",
    "model",
    "model_source",
    "profile",
    "_profile_dir",
    "dynamic_role_file",
    "role_source_ownership",
    "effort",
    "forked_from",
    "managed_mcp_config",
    "claude_config_dir",
    "claude_projects_root",
    "profile_launch",
    "explicit_stop",
];

// Save deduplication is a hint, not a source of state. Bound it independently
// of both the document size and the number of workspaces visited.
static RECENT_DOCUMENTS: Mutex<VecDeque<(PathBuf, [u8; 32])>> = Mutex::new(VecDeque::new());
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

pub(crate) const RUNTIME_STATE_FILENAME: &str = "state.json";

///
/// `state.py:41`。
pub fn runtime_state_path(workspace: &Path) -> PathBuf {
    runtime_dir(workspace).join(RUNTIME_STATE_FILENAME)
}

fn fingerprint(state: &Value) -> Option<[u8; 32]> {
    let mut hash = Sha256::new();
    serde_json::to_writer(&mut hash, state).ok()?;
    Some(hash.finalize().into())
}
fn cache_equals(path: &Path, state: &Value) -> bool {
    let digest = RECENT_DOCUMENTS.lock().ok().and_then(|writes| {
        writes.iter().find(|(p, _)| p == path).map(|(_, digest)| *digest)
    });
    digest.is_some_and(|digest| Some(digest) == fingerprint(state))
}
fn cache_set(path: &Path, state: &Value) {
    let Some(digest) = fingerprint(state) else { return };
    if let Ok(mut writes) = RECENT_DOCUMENTS.lock() {
        writes.retain(|(p, _)| p != path);
        if writes.len() == 64 { writes.pop_front(); }
        writes.push_back((path.to_owned(), digest));
    }
}

fn unique_tmp(path: &Path, suffix: &str) -> PathBuf {
    let name = path
        .file_name()
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    path.with_file_name(format!("{name}.{}.{seq}.{suffix}", std::process::id()))
}

// 故障注入(测试):**per-call-index 谓词**。FAULT_PLAN[i] = 第 i 次 atomic_replace 的 errno
// (0=成功)。这是对抗检查的 critical 修复:递减计数器无法表达 self-heal restore 分支需要的
// 非连续 succeed/fail 序列(loop 失败、path→backup 成功、heal→path 失败、restore 成功/失败),
// 故崩溃安全不变量「原 state 经 backup 还原」原先根本不可测。
#[cfg(test)]
thread_local! {
    static FAULT_PLAN: std::cell::RefCell<Vec<i32>> = const { std::cell::RefCell::new(Vec::new()) };
    static FAULT_IDX: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn atomic_replace(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(test)]
    {
        let idx = FAULT_IDX.with(|c| {
            let i = c.get();
            c.set(i + 1);
            i
        });
        let errno = FAULT_PLAN.with(|p| p.borrow().get(idx).copied().unwrap_or(0));
        if errno != 0 {
            return Err(io::Error::from_raw_os_error(errno));
        }
    }
    std::fs::rename(from, to)
}

/// `_retryable_replace_error`:PermissionError 或 errno ∈ {EACCES, EPERM, EBUSY}。
fn retryable_replace_error(e: &io::Error) -> bool {
    if let Some(errno) = e.raw_os_error() {
        return errno == libc::EACCES || errno == libc::EPERM || errno == libc::EBUSY;
    }
    e.kind() == io::ErrorKind::PermissionDenied
}

fn errno_name(errno: Option<i32>) -> Option<&'static str> {
    match errno {
        Some(e) if e == libc::EACCES => Some("EACCES"),
        Some(e) if e == libc::EPERM => Some("EPERM"),
        Some(e) if e == libc::EBUSY => Some("EBUSY"),
        Some(e) if e == libc::ENOSPC => Some("ENOSPC"),
        _ => None,
    }
}

/// `runtime.py:_runtime_lock` 的 flock 版(RAII;Drop 释放)。state-save 不发锁事件。
///
/// 0.5.x Windows portability Batch 2: migrated to
/// `crate::platform::file_lock::{try_lock_once_nonblocking, unlock}` so
/// the same polling loop + timeout + `StateError::Locked(name)` shape
/// works on both Unix (`flock`) and Windows (`LockFileEx`) — 1:1
/// semantic mapping. The Batch 0 non-Unix `not_yet_implemented`
/// fallback is now removed (CR C-2 fallback burn-down; grep guard
/// `platform_fallback_burndown_batch0.rs` flipped in this batch).
pub(crate) struct RuntimeLock {
    #[allow(dead_code)]
    file: std::fs::File,
}

impl RuntimeLock {
    fn acquire(workspace: &Path, name: &str, timeout: f64) -> Result<Self, StateError> {
        Self::acquire_at(&runtime_dir(workspace), name, timeout)
    }

    fn open(dir: &Path, name: &str) -> Result<std::fs::File, StateError> {
        let lock_path = dir.join(format!("{name}.lock"));
        if let Some(parent) = lock_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)?;
        Ok(file)
    }

    fn acquire_at(dir: &Path, name: &str, timeout: f64) -> Result<Self, StateError> {
        let file = Self::open(dir, name)?;
        let start = Instant::now();
        loop {
            match crate::platform::file_lock::try_lock_once_nonblocking(&file) {
                Ok(true) => return Ok(Self { file }),
                Ok(false) => {
                    if start.elapsed().as_secs_f64() >= timeout {
                        return Err(StateError::Locked(name.to_string()));
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(e) => {
                    // Byte-preserving: a real I/O error surfaces as a
                    // `StateError::Io` (via `From<io::Error>`), same as
                    // the current inline code would if `file.open()`
                    // failed. The lock-would-block case took the
                    // Ok(false) arm above.
                    return Err(StateError::from(e));
                }
            }
        }
    }
}

impl Drop for RuntimeLock {
    fn drop(&mut self) {
        // Best-effort unlock. OS releases on handle close if this fails.
        let _ = crate::platform::file_lock::unlock(&self.file);
    }
}

/// Serialize team allocation through receiver publication, not the interactive
/// client lifetime. Planning must not create artifacts in the workspace.
pub(crate) fn reserve_leader_launch(workspace: &Path) -> Result<RuntimeLock, StateError> {
    let dir = crate::leader::registry::registry_dir().or_else(|| std::env::home_dir()
        .map(|home| home.join(".team-agent/leaders"))).ok_or_else(|| StateError::TeamSelect("no leader registry home".into()))?;
    let key = format!("launch-{}", crate::leader::registry::workspace_hash(workspace));
    RuntimeLock::acquire_at(&dir, &key, 15.0)
}

#[cfg(unix)]
fn team_owner_lock_name(team: &str) -> String {
    format!("team-owner-{:x}", Sha256::digest(team.as_bytes()))
}

/// A reset pins its team's owner without locking unrelated seats or holding
/// state-save during native I/O. An ownership writer already in flight wins.
#[cfg(unix)]
pub(crate) fn reserve_team_owner(workspace: &Path, team: &str) -> Result<RuntimeLock, StateError> {
    let name = team_owner_lock_name(team);
    let file = RuntimeLock::open(&runtime_dir(workspace), &name)?;
    file.try_lock_shared().map_err(|e| match e {
        std::fs::TryLockError::WouldBlock => StateError::Locked(name),
        std::fs::TryLockError::Error(e) => StateError::from(e),
    })?;
    Ok(RuntimeLock { file })
}

#[cfg(test)]
pub(crate) fn acquire_state_save_lock(
    workspace: &Path,
    timeout: f64,
) -> Result<RuntimeLock, StateError> {
    RuntimeLock::acquire(workspace, "state-save", timeout)
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum SeatMerge {
    #[default]
    Standard,
    KeepForkTargets,
    DiscardSession,
}

///
/// `save_runtime_state`(bug-084)。`state` 是 state.json 的内存 Value(插入序保留)。
/// 注:Python 在此还调 `_migrate_state_identity`(identity slice 落地后接入;本 slice 不改 state 内容)。
pub fn save_runtime_state(workspace: &Path, state: &Value) -> Result<(), StateError> {
    save_runtime_state_with_merge_options(
        workspace,
        state,
        &[],
        None,
        &[],
        None,
        &[],
        None,
        None,
        SeatMerge::Standard,
    )
}

pub(crate) fn save_runtime_state_with_receiver_authority(
    workspace: &Path,
    state: &Value,
    receiver_team_key: &str,
    exact_owner_seed_to_clear: Option<&Value>,
) -> Result<(), StateError> {
    save_runtime_state_with_merge_options(
        workspace,
        state,
        &[],
        None,
        &[],
        None,
        &[],
        Some(receiver_team_key),
        exact_owner_seed_to_clear,
        SeatMerge::Standard,
    )
}


#[cfg(test)]
pub(crate) fn save_runtime_state_with_lifecycle_topology_authority(
    workspace: &Path,
    state: &Value,
    topology_team_key: &str,
    agent_ids: &[&str],
) -> Result<(), StateError> {
    save_runtime_state_with_merge_options(
        workspace,
        state,
        &[],
        None,
        &[],
        Some(topology_team_key),
        agent_ids,
        None,
        None,
        SeatMerge::Standard,
    )
}

#[cfg(test)]
pub(crate) fn save_runtime_state_with_lifecycle_topology_authority_and_capture_backfill_skip(
    workspace: &Path,
    state: &Value,
    skip_capture_backfill_team_key: &str,
    skip_capture_backfill_agent_ids: &[&str],
    topology_agent_ids: &[&str],
) -> Result<(), StateError> {
    save_runtime_state_with_merge_options(
        workspace,
        state,
        &[],
        Some(skip_capture_backfill_team_key),
        skip_capture_backfill_agent_ids,
        Some(skip_capture_backfill_team_key),
        topology_agent_ids,
        None,
        None,
        SeatMerge::Standard,
    )
}

pub(crate) fn save_runtime_state_with_deleted_agents(
    workspace: &Path,
    state: &Value,
    deleted_agent_ids: &[&str],
) -> Result<(), StateError> {
    save_runtime_state_with_merge_options(
        workspace,
        state,
        deleted_agent_ids,
        None,
        &[],
        None,
        &[],
        None,
        None,
        SeatMerge::KeepForkTargets,
    )
}

#[cfg(test)]
pub(crate) fn save_runtime_state_with_team_tombstoned_agents(
    workspace: &Path,
    state: &Value,
    tombstoned_team_key: &str,
    tombstoned_agent_ids: &[&str],
) -> Result<(), StateError> {
    save_runtime_state_with_merge_options(
        workspace,
        state,
        &[],
        Some(tombstoned_team_key),
        tombstoned_agent_ids,
        None,
        &[],
        None,
        None,
        SeatMerge::DiscardSession,
    )
}

#[cfg(test)]
pub(crate) fn save_runtime_state_with_team_tombstone_lifecycle_topology_authority(
    workspace: &Path,
    state: &Value,
    tombstoned_team_key: &str,
    agent_ids: &[&str],
) -> Result<(), StateError> {
    save_runtime_state_with_merge_options(
        workspace,
        state,
        &[],
        Some(tombstoned_team_key),
        agent_ids,
        Some(tombstoned_team_key),
        agent_ids,
        None,
        None,
        SeatMerge::DiscardSession,
    )
}

#[expect(clippy::too_many_arguments, reason = "shared state writers pass explicit seat and receiver authorities")]
fn save_runtime_state_with_merge_options(
    workspace: &Path,
    state: &Value,
    deleted_agent_ids: &[&str],
    skip_capture_backfill_team_key: Option<&str>,
    skip_capture_backfill_agent_ids: &[&str],
    topology_update_team_key: Option<&str>,
    topology_update_agent_ids: &[&str],
    receiver_update_team_key: Option<&str>,
    exact_owner_seed_to_clear: Option<&Value>,
    seat_merge: SeatMerge,
) -> Result<(), StateError> {
    persist_runtime_state_with_merge_options_and_expected(workspace, state, MergeOptions {
        deleted_agent_ids,
        skip_capture_backfill_team_key,
        skip_capture_backfill_agent_ids,
        topology_update_team_key,
        topology_update_agent_ids,
        receiver_update_team_key,
        exact_owner_seed_to_clear,
        seat_merge,
        ..MergeOptions::default()
    })
}

pub(crate) fn save_runtime_state_with_receiver_authority_and_expected(
    workspace: &Path,
    state: &Value,
    receiver_team_key: &str,
    expected_owner: &Value,
    expected_receiver: &Value,
) -> Result<(), StateError> {
    persist_runtime_state_with_merge_options_and_expected(workspace, state, MergeOptions {
        receiver_update_team_key: Some(receiver_team_key),
        expected_owner_receiver: Some((expected_owner, expected_receiver, false)),
        ..MergeOptions::default()
    })
}

pub(crate) fn save_runtime_state_with_exact_owner_receiver_cleanup(
    workspace: &Path,
    state: &Value,
    team_key: &str,
    expected_owner: &Value,
    expected_receiver: &Value,
) -> Result<(), StateError> {
    persist_runtime_state_with_merge_options_and_expected(workspace, state, MergeOptions {
        receiver_update_team_key: Some(team_key),
        exact_owner_receiver_to_clear: Some((team_key, expected_owner, expected_receiver)),
        ..MergeOptions::default()
    })
}

pub(crate) fn save_runtime_state_with_exact_owner_receiver_restore(
    workspace: &Path,
    state: &Value,
    team_key: &str,
    expected_owner: &Value,
    expected_receiver: &Value,
    previous_owner: &Value,
    previous_receiver: &Value,
) -> Result<(), StateError> {
    persist_runtime_state_with_merge_options_and_expected(workspace, state, MergeOptions {
        receiver_update_team_key: Some(team_key),
        exact_owner_receiver_to_restore: Some((
            team_key, expected_owner, expected_receiver, previous_owner, previous_receiver,
        )),
        ..MergeOptions::default()
    })
}

#[derive(Default)]
struct MergeOptions<'a> {
    deleted_agent_ids: &'a [&'a str],
    skip_capture_backfill_team_key: Option<&'a str>,
    skip_capture_backfill_agent_ids: &'a [&'a str],
    topology_update_team_key: Option<&'a str>,
    topology_update_agent_ids: &'a [&'a str],
    receiver_update_team_key: Option<&'a str>,
    exact_owner_seed_to_clear: Option<&'a Value>,
    expected_owner_receiver: Option<(&'a Value, &'a Value, bool)>,
    exact_owner_receiver_to_clear: Option<(&'a str, &'a Value, &'a Value)>,
    exact_owner_receiver_to_restore: Option<(&'a str, &'a Value, &'a Value, &'a Value, &'a Value)>,
    seat_merge: SeatMerge,
}

fn persist_runtime_state_with_merge_options_and_expected(
    workspace: &Path,
    state: &Value,
    options: MergeOptions<'_>,
) -> Result<(), StateError> {
    let MergeOptions {
        deleted_agent_ids, skip_capture_backfill_team_key, skip_capture_backfill_agent_ids,
        topology_update_team_key, topology_update_agent_ids, receiver_update_team_key,
        exact_owner_seed_to_clear, expected_owner_receiver, exact_owner_receiver_to_clear,
        exact_owner_receiver_to_restore, seat_merge,
    } = options;
    let path = runtime_state_path(workspace);
    // Python `state.py:497`:先对入参 state 跑 `_migrate_state_identity`(就地填缺失 leader uuid)。
    // 我们 `&Value` 不可变 → 克隆后迁移,后续比较/写入/缓存/self-heal 全走 `migrated`。
    // 该步**不**包 try/except → 错误 propagate(对齐 Python)。
    let mut migrated = state.clone();
    migrate_state_identity(&mut migrated, &SystemEnv, workspace)?;
    // Stage 3 save-output canonical-aware strip (architect direction
    // 2026-06-24, .team/artifacts/stage3-save-strip-fix.md): when the
    // state carries a canonical `teams.<active>.team_owner` record, drop
    // the legacy top-level `team_owner / leader_receiver / owner_epoch`
    // before any cache comparison. The pre-fix order ran a `cache_equals`
    // check against the RAW (pre-strip) state at the function entry — if
    // disk and cache were already in the dual-source (post-restart /
    // post-shutdown) shape, the early return would skip the cleanup
    // entirely. Moving migrate+strip ahead of every cache_equals makes
    // the canonical-only shape the cache invariant for new writes.
    crate::state::ownership::strip_top_level_ownership_if_canonical_present(&mut migrated);
    // Exact-seed cleanup must observe lock-held disk, not a pre-lock cache or
    // byte-equality hit. A matching in-memory document would otherwise no-op
    // and leave the seed, or skip copying a concurrent owner.
    let skip_pre_lock_fast_path = super::abnormal_watch::needs_compaction(&migrated)
        || exact_owner_seed_to_clear.is_some()
        || expected_owner_receiver.is_some()
        || exact_owner_receiver_to_clear.is_some()
        || exact_owner_receiver_to_restore.is_some();
    if !skip_pre_lock_fast_path && cache_equals(&path, &migrated) {
        return Ok(());
    }
    // 与磁盘已有内容「迁移后」相同 → 更新缓存返回(避免无谓重写)。字节对拍 Python:对 `existing` 先
    // `normalize_agent_session_state` + `_migrate_state_identity` 再比(读/迁移失败 try/except: pass →
    // 落写路径)。**修对抗 P1**:此前比较 raw `existing` 漏了这两步,会把「磁盘已是迁移等价形」的 legacy
    // 文件误判为不同而 spurious 重写,破坏 load+save 字节恒等。
    if !skip_pre_lock_fast_path && path.exists() {
        if let Ok(text) = std::fs::read_to_string(&path) {
            if let Ok(mut existing) = serde_json::from_str::<Value>(&text) {
                normalize_agent_session_state(&mut existing);
                let _ = migrate_state_identity(&mut existing, &SystemEnv, workspace);
                // Stage 3 save-output strip applied to `existing` too so
                // the equality comparison is between two canonical-only
                // shapes. Without this, a pre-fix dual-source disk state
                // would never match the post-fix canonical-only `migrated`
                // and would force a spurious rewrite on every save.
                crate::state::ownership::strip_top_level_ownership_if_canonical_present(
                    &mut existing,
                );
                if existing == migrated {
                    cache_set(&path, &migrated);
                    return Ok(());
                }
            }
        }
    }

    // Order ownership before state-save: a pinned reset publishes under state-save.
    #[cfg(unix)]
    let _owner = receiver_update_team_key
        .map(|team| RuntimeLock::acquire(workspace, &team_owner_lock_name(team), 2.0))
        .transpose()?;
    let _lock = RuntimeLock::acquire(workspace, "state-save", 2.0)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut latest = read_latest_state_under_lock(workspace, &path);
    if let Some((expected_owner, expected_receiver, _)) = expected_owner_receiver {
        // Claim inception also compares an absent ownership slot. Legacy root
        // records participate only when their team identity matches the target.
        let entry = latest
            .as_ref()
            .and_then(|latest| match receiver_update_team_key {
                Some(team) => latest
                    .get("teams")
                    .and_then(|teams| teams.get(team))
                    .or_else(|| {
                        (crate::state::projection::team_state_key(latest) == team).then_some(latest)
                    }),
                None => Some(latest),
            });
        let readable_or_missing = match latest.as_ref() {
            Some(latest) => latest.is_object() && entry.is_none_or(Value::is_object),
            None => !path.try_exists()?,
        };
        let expected_matches = readable_or_missing
            && entry
                .and_then(|entry| entry.get("team_owner"))
                .unwrap_or(&Value::Null)
                == expected_owner
            && entry
                .and_then(|entry| entry.get("leader_receiver"))
                .unwrap_or(&Value::Null)
                == expected_receiver;
        if !expected_matches {
            return Err(StateError::SaveConflict(
                "fresh caller owner/receiver changed before commit".to_string(),
            ));
        }
    }
    let mut claim_rows = None;
    if let Some(latest) = latest.as_mut() {
        if let Some(team) = topology_update_team_key.or(receiver_update_team_key) {
            let scoped_claim = matches!(expected_owner_receiver, Some((_, _, true)));
            if scoped_claim && latest["teams"].get(team).is_some() && latest["station_projection"] != true {
                migrate_team_key_to_match_active_team(latest);
            }
            let root_key = team_state_key(&migrated);
            let canonical_rebase = root_key != team && latest["teams"][&root_key]["team_key"] == root_key
                && migrated["teams"][team]["team_key"] == team;
            if canonical_rebase {
                // Preserve the existing primary and same-session projection rules.
                migrated = super::projection::merge_committed_team(latest, &migrated["teams"][team], team);
                crate::state::ownership::strip_top_level_ownership_if_canonical_present(&mut migrated);
            }
            if scoped_claim {
                // The CAS uses migrated identities, but the claim owns only its target.
                // Keep the literal sibling rows for publication after the shared merge.
                let mut raw: Value = serde_json::from_str(&std::fs::read_to_string(&path)?)?;
                let mut rows = raw.get_mut("teams").and_then(Value::as_object_mut)
                    .map(std::mem::take).unwrap_or_default();
                let primary = latest.get("session_name").and_then(Value::as_str)
                    .filter(|name| !name.is_empty()).map(|_| team_state_key(latest));
                let keep_root = primary.as_deref().map_or(!rows.is_empty(), |key| key != team)
                    && latest["active_team_key"] != team
                    && migrated["teams"][team]["topology_convergence"]["status"] != "converged";
                if let Some(key) = primary.filter(|key| key != team) {
                    // A legacy primary may live only at the root. Materialize its row
                    // from the lock-held root, never the claim's pre-lock mirror.
                    rows.entry(key).or_insert_with(|| super::projection::compact_team_state(latest));
                }
                let target = migrated["teams"][team].take();
                if !canonical_rebase && keep_root {
                    migrated = latest.clone();
                }
                // A stale sibling roster must not trigger a conflict in the shared merge.
                migrated["teams"] = Value::Object(rows.clone());
                migrated["teams"][team] = target;
                claim_rows = Some((team, rows));
            } else if let (Some(rows), Some(on_disk)) = (migrated.get_mut("teams").and_then(Value::as_object_mut),
                latest["teams"].as_object()) {
                for (key, entry) in on_disk {
                    if key != team && entry["team_key"].as_str() == Some(key.as_str()) {
                        rows.insert(key.clone(), entry.clone());
                    }
                }
            }
        }
        let deleted = deleted_agent_ids
            .iter()
            .copied()
            .filter(|id| !id.is_empty())
            .map(str::to_string)
            .collect::<BTreeSet<_>>();
        let skip_capture_backfill = skip_capture_backfill_agent_ids
            .iter()
            .copied()
            .filter(|id| !id.is_empty())
            .map(str::to_string)
            .collect::<BTreeSet<_>>();
        let topology_updates = topology_update_team_key
            .into_iter()
            .flat_map(|team_key| {
                topology_update_agent_ids
                    .iter()
                    .copied()
                    .filter(|id| !id.is_empty())
                    .map(move |agent_id| (team_key.to_string(), agent_id.to_string()))
            })
            .collect::<BTreeSet<_>>();
        let receiver_updates = receiver_update_team_key
            .into_iter()
            .filter(|team_key| !team_key.is_empty())
            .map(str::to_string)
            .collect::<BTreeSet<_>>();
        apply_persist_merge_contract_with_fork_target_preservation(
            &mut migrated,
            latest,
            &deleted,
            skip_capture_backfill_team_key,
            &skip_capture_backfill,
            &topology_updates,
            &receiver_updates,
            receiver_update_team_key.zip(exact_owner_seed_to_clear),
            exact_owner_receiver_to_clear,
            exact_owner_receiver_to_restore,
            seat_merge,
        )?;
    }
    super::abnormal_watch::compact_after_merge(&mut migrated, latest.as_ref(), deleted_agent_ids);
    if let Some((team, mut rows)) = claim_rows {
        rows.insert(team.to_string(), migrated["teams"][team].take());
        migrated["teams"] = Value::Object(rows);
    }
    // Stage 3 save-output strip second pass (defence-in-depth): after the
    // `preserve_latest_roster_entries` lock-held merge, a future addition
    // to the preserve path could re-introduce root owner fields from the
    // on-disk latest. Re-strip here so the serialized payload is always
    // canonical-only when a canonical teams.<key>.team_owner is present.
    crate::state::ownership::strip_top_level_ownership_if_canonical_present(&mut migrated);
    write_state_under_lock(workspace, &path, &migrated)
}

pub(super) fn commit_scoped_claim(
    workspace: &Path,
    state: &Value,
    team: &str,
    expected_owner: &Value,
    expected_receiver: &Value,
) -> Result<(), StateError> {
    persist_runtime_state_with_merge_options_and_expected(workspace, state, MergeOptions {
        receiver_update_team_key: Some(team),
        expected_owner_receiver: Some((expected_owner, expected_receiver, true)),
        ..MergeOptions::default()
    })
}

/// Apply a bounded writer to disk under state-save, without a cache shortcut.
pub(super) fn update_runtime_state(
    workspace: &Path,
    update: impl FnOnce(&Value) -> Result<Value, StateError>,
) -> Result<Value, StateError> {
    update_runtime_state_with_lifecycle_target(workspace, &[], None, update)
}

/// Keep bounded StartAgent's exact team/seat authority inside the same state-save
/// transaction. Ordinary deltas retain every existing stale-writer guard.
pub(super) fn update_runtime_state_with_lifecycle_target(
    workspace: &Path,
    targets: &[(&str, &str)],
    skip_capture_backfill: Option<(&str, &[&str])>,
    update: impl FnOnce(&Value) -> Result<Value, StateError>,
) -> Result<Value, StateError> {
    update_runtime_state_with_authority(workspace, targets, skip_capture_backfill, None, None, update)
}

pub(super) fn update_runtime_state_with_receiver(
    workspace: &Path,
    team: &str,
    update: impl FnOnce(&Value) -> Result<Value, StateError>,
) -> Result<Value, StateError> {
    update_runtime_state_with_authority(workspace, &[], None, Some(team), Some((team, &[], SeatMerge::Standard)), update)
}

pub(super) fn update_runtime_state_with_authority(
    workspace: &Path,
    targets: &[(&str, &str)],
    skip_capture_backfill: Option<(&str, &[&str])>,
    receiver_team: Option<&str>,
    scoped: Option<(&str, &[&str], SeatMerge)>,
    update: impl FnOnce(&Value) -> Result<Value, StateError>,
) -> Result<Value, StateError> {
    let path = runtime_state_path(workspace);
    let _lock = RuntimeLock::acquire(workspace, "state-save", 2.0)?;
    // Malformed/unreadable state is an error, never an empty store.
    let mut latest = match std::fs::read_to_string(&path) {
        Ok(text) => decode_runtime_projection(workspace, &text)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => json!({}),
        Err(error) => return Err(error.into()),
    };
    // A scoped writer owns one entry. Keep the untouched rows from the
    // lock-held file, including fields that identity migrations normalize.
    let siblings = scoped.and_then(|_| latest["teams"].as_object().cloned());
    normalize_agent_session_state(&mut latest);
    migrate_state_identity(&mut latest, &SystemEnv, workspace)?;
    let _ = migrate_active_team_key(&mut latest);
    if scoped.is_some() && latest["station_projection"] != true {
        migrate_team_key_to_match_active_team(&mut latest);
    }
    let mut committed = update(&latest)?;
    let topology_updates = targets.iter()
        .map(|(team, agent)| ((*team).to_owned(), (*agent).to_owned())).collect();
    let skip_agents: BTreeSet<String> = skip_capture_backfill
        .map(|(_, agents)| agents.iter().map(|agent| (*agent).to_owned()).collect())
        .unwrap_or_default();
    let deleted = scoped.map_or(&[][..], |(_, deleted, _)| deleted);
    apply_persist_merge_contract_with_fork_target_preservation(
        &mut committed, &latest, &deleted.iter().map(|id| (*id).to_owned()).collect(),
        skip_capture_backfill.map(|(team, _)| team),
        &skip_agents, &topology_updates,
        &receiver_team.into_iter().map(str::to_owned).collect(), None, None, None,
        scoped.map_or(SeatMerge::Standard, |(_, _, policy)| policy),
    )?;
    migrate_state_identity(&mut committed, &SystemEnv, workspace)?;
    if let Some((team, _, _)) = scoped {
        super::abnormal_watch::compact_after_merge(&mut committed, Some(&latest), deleted);
        if let (Some(rows), Some(targets)) = (siblings, committed.get_mut("teams").and_then(Value::as_object_mut)) {
            for (key, row) in rows {
                if key != team && row["team_key"].as_str() == Some(&key) {
                    targets.insert(key, row);
                }
            }
        }
    }
    crate::state::ownership::strip_top_level_ownership_if_canonical_present(&mut committed);
    if committed == latest {
        cache_set(&path, &committed);
        return Ok(committed);
    }
    write_state_under_lock(workspace, &path, &committed)?;
    Ok(committed)
}

fn write_state_under_lock(
    workspace: &Path,
    path: &Path,
    migrated: &Value,
) -> Result<(), StateError> {
    // Shared retry/self-heal/atomic replacement path; caller owns state-save.
    let payload = serde_json::to_string_pretty(migrated)?;
    let delays = [0.05_f64, 0.2, 0.5];

    for attempt in 0..=delays.len() {
        let tmp = unique_tmp(path, "tmp");
        let result: io::Result<()> = (|| {
            std::fs::write(&tmp, payload.as_bytes())?;
            atomic_replace(&tmp, path)
        })();
        let _ = std::fs::remove_file(&tmp); // finally: unlink missing_ok
        match result {
            Ok(()) => {
                cache_set(path, migrated);
                return Ok(());
            }
            Err(e) => {
                let retryable = retryable_replace_error(&e);
                if !retryable || attempt >= delays.len() {
                    if retryable {
                        return self_heal(workspace, path, &payload, migrated, attempt + 1, &e);
                    }
                    return Err(StateError::Io(e));
                }
                let _ = EventLog::new(workspace).write(
                    "runtime.state.save_retry",
                    json!({
                        "attempt": attempt + 1,
                        "errno": e.raw_os_error(),
                        "errno_name": errno_name(e.raw_os_error()),
                        "error": e.to_string(),
                    }),
                );
                std::thread::sleep(Duration::from_secs_f64(delays[attempt]));
            }
        }
    }
    Err(StateError::SaveFailed(
        "retry loop exhausted without return".to_string(),
    ))
}

fn read_latest_state_under_lock(workspace: &Path, path: &Path) -> Option<Value> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut latest = serde_json::from_str::<Value>(&text).ok()?;
    normalize_agent_session_state(&mut latest);
    let _ = migrate_state_identity(&mut latest, &SystemEnv, workspace);
    let _ = migrate_active_team_key(&mut latest);
    Some(latest)
}

#[cfg(test)]
fn apply_persist_merge_contract(
    incoming: &mut Value,
    latest: &Value,
    receiver_updates: &BTreeSet<String>,
) -> Result<(), StateError> {
    apply_persist_merge_contract_with_fork_target_preservation(
        incoming,
        latest,
        &BTreeSet::new(),
        None,
        &BTreeSet::new(),
        &BTreeSet::new(),
        receiver_updates,
        None,
        None,
        None,
        SeatMerge::Standard,
    )
}

#[expect(clippy::too_many_arguments, reason = "the merge contract distinguishes each scoped write authority")]
fn apply_persist_merge_contract_with_fork_target_preservation(
    incoming: &mut Value,
    latest: &Value,
    deleted_agent_ids: &BTreeSet<String>,
    skip_capture_backfill_team_key: Option<&str>,
    skip_capture_backfill_agent_ids: &BTreeSet<String>,
    topology_updates: &BTreeSet<(String, String)>,
    receiver_updates: &BTreeSet<String>,
    exact_owner_seed_to_clear: Option<(&str, &Value)>,
    exact_owner_receiver_to_clear: Option<(&str, &Value, &Value)>,
    exact_owner_receiver_to_restore: Option<(&str, &Value, &Value, &Value, &Value)>,
    seat_merge: SeatMerge,
) -> Result<(), StateError> {
    // A0/R1: the projection gate only guards the TOP-LEVEL passes (top-level agents and
    // the top-level<->active-team cross projections depend on which team is active); the
    // per-team `teams.<k>.agents` merge below is team-key self-identifying and must run
    // even when another process flipped session_name/active_team_key between this
    // writer's load and save.
    let projection_matches = same_runtime_projection(incoming, latest);
    let top_level_team = incoming
        .get("active_team_key")
        .and_then(Value::as_str)
        .filter(|key| !key.is_empty())
        .map(str::to_string)
        .or_else(|| Some(team_state_key(incoming)))
        .or_else(|| Some(team_state_key(latest)));
    let skip_top_level_capture_backfill =
        should_skip_capture_backfill(top_level_team.as_deref(), skip_capture_backfill_team_key);
    if projection_matches {
        // A freshly projected canonical roster can differ from the persisted root
        // mirror (for example during leader inception). Guard that projection
        // against the lock-held canonical team, not obsolete/misassigned root
        // rows. Nonprojected and legacy writers keep their existing root guard;
        // concurrent changes to the canonical roster remain protected below.
        let canonical_projection = top_level_team
            .as_deref()
            .and_then(|team| {
                let incoming_agents = incoming.get("teams")?.get(team)?.get("agents")?;
                if !incoming_agents.is_object() || incoming.get("agents") != Some(incoming_agents) {
                    return None;
                }
                latest.get("teams")?.get(team)
                    .filter(|entry| entry.get("agents").is_some_and(Value::is_object))
            })
            .cloned()
            .map(|mut entry| {
                // Match the root read contract without changing canonical rows.
                normalize_agent_session_state(&mut entry);
                entry
            });
        let latest_projection = canonical_projection.as_ref().unwrap_or(latest);
        // Stage 3c keeps owner epochs on canonical team entries, not the root.
        let incoming_projection = canonical_projection.as_ref()
            .and(top_level_team.as_deref())
            .and_then(|team| incoming.get("teams")?.get(team))
            .unwrap_or(incoming);
        let mut topology_update_agent_ids =
            topology_updates_for_team(topology_updates, top_level_team.as_deref());
        topology_update_agent_ids.extend(endpoint_convergence_invalidated_agents(
            incoming_projection, latest_projection, top_level_team.as_deref().is_some_and(|team| receiver_updates.contains(team)),
        ));
        preserve_latest_retired_agents(incoming, latest_projection, &topology_update_agent_ids)?;
        // 0.5.26 (§7.3): top-level projection uses the incoming root state's
        // implicit "alive" shape (top-level agents are always the active team).
        // Passing `None` for team lifecycle keeps historical behavior when the
        // active team is not lifecycle-marked.
        merge_agent_projection(
            "agents",
            incoming.get_mut("agents"),
            latest_projection.get("agents"),
            deleted_agent_ids,
            skip_top_level_capture_backfill,
            skip_capture_backfill_agent_ids,
            &topology_update_agent_ids,
            None,
            seat_merge,
        )?;
        // Stage 3c (identity-boundary unified plan, architect direction
        // 2026-06-23): top-level owner copy-back removed. Pre-3c this
        // copied legacy `state.{team_owner, leader_receiver, owner_epoch}`
        // from disk's latest back into the incoming save — the persist-side
        // mirror of the projection promote that 3b removed. With Stage 3a's
        // write_owner funneling all owner mutations and 3b's projection
        // cleanup, top-level owner truth is no longer authoritative; the
        // teams.<key> entry-scoped preservation at :370 remains so legacy
        // teams.<key>.team_owner entries still survive a save that omits
        // them.

        // 0.5.x Windows portability Batch 7 F6 (leader msg_700a016675d0):
        // preserve `state.transport.shim` across saves. The coordinator
        // writes this block when it spawns `windows-shim.exe` during
        // quick-start (see `coordinator::conpty_shim::finalize`).
        // Downstream saves inside the same quick-start (leader-persist,
        // worker-persist) construct their `incoming` state from an
        // in-memory copy that predates the shim-spawn, so without this
        // preserve step the shim block is silently dropped. That
        // clobber broke Batch 6 CHECK 6 (`shutdown` couldn't route to
        // the shim pid because `state.transport.shim.pid` was gone).
        preserve_transport_shim(incoming, latest);
        preserve_latest_endpoint_convergence_fields(incoming, latest_projection);
    }

    let latest_teams = latest.get("teams").and_then(Value::as_object);
    let Some(incoming_teams) = incoming.get_mut("teams").and_then(Value::as_object_mut) else {
        return Ok(());
    };
    if let Some(latest_teams) = latest_teams {
        for (team, latest_entry) in latest_teams {
            let Some(incoming_entry) = incoming_teams.get_mut(team) else {
                continue;
            };
            // Intentional semantic split with
            // `projection::resolve_runtime_team_scope`: that selector checks
            // alive/terminal state, but this lock-held merge cannot depend on
            // the mutable alive view. A change to either CURRENT_TEAM_ALIAS
            // mapping must evaluate the other. The legacy physical alias gets
            // active-team authority; every real sibling remains self-scoped.
            let canonical_current = incoming_entry.get("team_key").and_then(Value::as_str) == Some(CURRENT_TEAM_ALIAS)
                || latest_entry.get("team_key").and_then(Value::as_str) == Some(CURRENT_TEAM_ALIAS);
            let authority_team = if team == CURRENT_TEAM_ALIAS && !canonical_current {
                top_level_team.as_deref()
            } else {
                Some(team.as_str())
            };
            let mut topology_update_agent_ids =
                topology_updates_for_team(topology_updates, authority_team);
            let receiver_update_authoritative =
                authority_team.is_some_and(|team_key| receiver_updates.contains(team_key));
            topology_update_agent_ids.extend(endpoint_convergence_invalidated_agents(
                incoming_entry, latest_entry, receiver_update_authoritative,
            ));
            let projection = format!("teams.{team}.agents");
            // 0.5.26 (`.team/artifacts/stale-team-saveconflict-locate.md` §7.3):
            // decide the containing team's aliveness from BOTH sides — a shutdown
            // that stamped the incoming as non-alive would otherwise leak the
            // stale latest into the conflict path. `false` on either side kills
            // the live-topology protection so a dead sibling's stale pane can't
            // block a live sibling's write.
            let team_alive = Some(
                crate::state::projection::team_is_alive_candidate(latest_entry)
                    && incoming_entry
                        .as_object()
                        .map(|_| crate::state::projection::team_is_alive_candidate(incoming_entry))
                        .unwrap_or(true),
            );
            preserve_latest_retired_agents(
                incoming_entry,
                latest_entry,
                &topology_update_agent_ids,
            )?;
            merge_agent_projection(
                &projection,
                incoming_entry.get_mut("agents"),
                latest_entry.get("agents"),
                deleted_agent_ids,
                should_skip_capture_backfill(authority_team, skip_capture_backfill_team_key),
                skip_capture_backfill_agent_ids,
                &topology_update_agent_ids,
                team_alive,
                seat_merge,
            )?;
            preserve_latest_ownership_fields(
                incoming_entry,
                latest_entry,
                receiver_update_authoritative,
            );
            if let Some((clear_team, seed)) = exact_owner_seed_to_clear {
                if team == clear_team {
                    apply_lock_held_exact_owner_cleanup(incoming_entry, latest_entry, seed);
                }
            }
            if let Some((clear_team, seed, expected_receiver)) = exact_owner_receiver_to_clear {
                if team == clear_team {
                    apply_lock_held_exact_owner_receiver_cleanup(
                        incoming_entry,
                        latest_entry,
                        seed,
                        Some(expected_receiver),
                    );
                }
            }
            if let Some((
                restore_team,
                expected_owner,
                expected_receiver,
                previous_owner,
                previous_receiver,
            )) = exact_owner_receiver_to_restore
            {
                if team == restore_team {
                    apply_lock_held_exact_owner_receiver_restore(
                        incoming_entry,
                        latest_entry,
                        expected_owner,
                        expected_receiver,
                        previous_owner,
                        previous_receiver,
                    );
                }
            }
            preserve_latest_endpoint_convergence_fields(incoming_entry, latest_entry);
        }
    }
    Ok(())
}

// Claim may invalidate a server-local pane only at the actual endpoint change.
// Replayed convergence markers and concurrent/newer live cohorts have no such authority.
fn endpoint_convergence_invalidated_agents(
    incoming: &Value,
    latest: &Value,
    authorized: bool,
) -> BTreeSet<String> {
    let endpoint = |value: &Value| {
        value
            .get("tmux_endpoint")
            .or_else(|| value.get("tmux_socket"))
            .and_then(Value::as_str)
            .map(str::to_string)
    };
    let marker = incoming.get("topology_convergence");
    if !authorized
        || endpoint(incoming) == endpoint(latest)
        || marker.and_then(|m| m.get("status")).and_then(Value::as_str) != Some("converged")
        || marker
            .and_then(|m| m.get("old_tmux_endpoint"))
            .and_then(Value::as_str)
            != endpoint(latest).as_deref()
        || marker
            .and_then(|m| m.get("new_tmux_endpoint"))
            .and_then(Value::as_str)
            != endpoint(incoming).as_deref()
        || ownership_epoch(incoming) < ownership_epoch(latest)
    {
        return BTreeSet::new();
    }
    incoming
        .get("agents")
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(|agents| agents.iter())
        .filter_map(|(id, row)| {
            let old = latest.get("agents")?.get(id)?;
            let pid = crate::lifecycle::carrier::pane_pid(old).filter(|pid| *pid > 1)?;
            (!crate::contract_runtime::framework::is_contract(row)
                && row.get("pane_id").is_none()
                && old.get("pane_id").is_some()
                && ["pane_pid", "pane_birth_identity", "spawn_epoch", "spawned_at"]
                    .iter()
                    .all(|key| row.get(key) == old.get(key))
                && crate::lifecycle::carrier::observe(old, pid).state.gone())
            .then(|| id.clone())
        })
        .collect()
}

fn topology_updates_for_team(
    topology_updates: &BTreeSet<(String, String)>,
    team_key: Option<&str>,
) -> BTreeSet<String> {
    topology_updates
        .iter()
        .filter(|(authority_team, _)| Some(authority_team.as_str()) == team_key)
        .map(|(_, agent_id)| agent_id.clone())
        .collect()
}

fn preserve_latest_retired_agents(
    incoming: &mut Value,
    latest: &Value,
    topology_update_agent_ids: &BTreeSet<String>,
) -> Result<(), StateError> {
    // A persisted retirement is lifecycle authority, so an ordinary stale
    // writer (notably a coordinator tick captured before remove-agent) cannot
    // resurrect its old roster row. Explicit lifecycle topology writers are
    // the only override: AddAgent uses that existing authority to consume the
    // tombstone, while remove itself supplies the newer tombstone as incoming.
    let retired = latest
        .get("agent_lifecycle")
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(|entries| entries.iter())
        .filter(|(agent_id, entry)| {
            !topology_update_agent_ids.contains(*agent_id)
                && entry.get("state").and_then(Value::as_str) == Some("retired")
        })
        .map(|(agent_id, entry)| (agent_id.clone(), entry.clone()))
        .collect::<Vec<_>>();
    if retired.is_empty() {
        return Ok(());
    }
    let Some(incoming) = incoming.as_object_mut() else {
        return Err(StateError::SaveFailed(
            "incoming runtime projection is not an object".to_string(),
        ));
    };
    if let Some(agents) = incoming.get_mut("agents").and_then(Value::as_object_mut) {
        for (agent_id, _) in &retired {
            agents.remove(agent_id);
        }
    }
    let lifecycle = incoming
        .entry("agent_lifecycle".to_string())
        .or_insert_with(|| serde_json::json!({}));
    let Some(lifecycle) = lifecycle.as_object_mut() else {
        return Err(StateError::SaveFailed(
            "incoming agent_lifecycle is not an object".to_string(),
        ));
    };
    for (agent_id, entry) in retired {
        lifecycle.insert(agent_id, entry);
    }
    Ok(())
}

/// 0.5.x Windows portability Batch 7 F6: copy `latest.transport.shim`
/// into `incoming` if the incoming save omitted it. The coordinator's
/// `conpty_shim::finalize` writes `state.transport.shim = {pid,
/// pipe_name, pipe_ready}` after Hello succeeds. If a subsequent save
/// in the same quick-start starts from a stale in-memory `Value` that
/// predates the finalize, this preserve step keeps the on-disk shim
/// block alive.
///
/// Only runs when the top-level projection matches (same active team
/// key + same session name) — no risk of leaking a shim block into
/// an unrelated projection.
///
/// Windows-relevant behavior; on Unix `transport.shim` is never
/// written, so this fn is a no-op (both branches see `None`).
fn preserve_transport_shim(incoming: &mut Value, latest: &Value) {
    // The shim block only matters when `latest` has one AND
    // `incoming` doesn't (or `incoming.transport` doesn't exist).
    let Some(latest_shim) = latest.get("transport").and_then(|t| t.get("shim")).cloned() else {
        return;
    };
    let Some(incoming_obj) = incoming.as_object_mut() else {
        return;
    };
    let transport = incoming_obj
        .entry("transport".to_string())
        .or_insert_with(|| serde_json::json!({}));
    let Some(transport_obj) = transport.as_object_mut() else {
        return;
    };
    // If the incoming already has a shim block, respect it (the
    // caller has authoritative newer state — e.g. shim was rotated).
    if transport_obj.contains_key("shim") {
        return;
    }
    transport_obj.insert("shim".to_string(), latest_shim);
}

fn should_skip_capture_backfill(
    current_team_key: Option<&str>,
    skip_team_key: Option<&str>,
) -> bool {
    match skip_team_key {
        Some(skip_team_key) => current_team_key == Some(skip_team_key),
        None => true,
    }
}

fn preserve_latest_ownership_fields(
    incoming: &mut Value,
    latest: &Value,
    receiver_update_authoritative: bool,
) {
    if !latest_has_preferable_ownership(incoming, latest, receiver_update_authoritative) {
        return;
    }
    let Some(incoming_obj) = incoming.as_object_mut() else {
        return;
    };
    for key in ["leader_receiver", "team_owner", "owner_epoch"] {
        if let Some(value) = latest.get(key).filter(|value| json_truthy(value)) {
            incoming_obj.insert(key.to_string(), value.clone());
        }
    }
}

fn apply_lock_held_exact_owner_cleanup(incoming: &mut Value, latest: &Value, seed: &Value) {
    apply_lock_held_exact_owner_receiver_cleanup(incoming, latest, seed, None);
}

fn apply_lock_held_exact_owner_receiver_cleanup(
    incoming: &mut Value,
    latest: &Value,
    seed: &Value,
    expected_receiver: Option<&Value>,
) {
    // Compare the lock-held disk owner and, when supplied, receiver to the
    // attempt-local grant. A same-owner receiver update is a concurrent
    // winner and must survive cleanup just like a different owner/epoch.
    let latest_owner = latest.get("team_owner");
    let receiver_matches =
        expected_receiver.is_none_or(|expected| latest.get("leader_receiver") == Some(expected));
    let Some(incoming_obj) = incoming.as_object_mut() else {
        return;
    };
    if latest_owner == Some(seed) && receiver_matches {
        incoming_obj.insert("team_owner".to_string(), Value::Null);
        incoming_obj.insert("leader_receiver".to_string(), Value::Null);
        if let Some(epoch) = latest.get("owner_epoch").cloned().or_else(|| {
            latest_owner
                .and_then(|owner| owner.get("owner_epoch"))
                .cloned()
        }) {
            incoming_obj.insert("owner_epoch".to_string(), epoch);
        }
        return;
    }
    for key in ["team_owner", "leader_receiver", "owner_epoch"] {
        match latest.get(key) {
            Some(value) => {
                incoming_obj.insert(key.to_string(), value.clone());
            }
            None => {
                incoming_obj.remove(key);
            }
        }
    }
}

fn apply_lock_held_exact_owner_receiver_restore(
    incoming: &mut Value,
    latest: &Value,
    expected_owner: &Value,
    expected_receiver: &Value,
    previous_owner: &Value,
    previous_receiver: &Value,
) {
    let latest_owner = latest.get("team_owner");
    let latest_receiver = latest.get("leader_receiver");
    let Some(incoming_obj) = incoming.as_object_mut() else {
        return;
    };
    if latest_owner == Some(expected_owner) && latest_receiver == Some(expected_receiver) {
        incoming_obj.insert("team_owner".to_string(), previous_owner.clone());
        incoming_obj.insert("leader_receiver".to_string(), previous_receiver.clone());
        if let Some(epoch) = previous_owner
            .get("owner_epoch")
            .cloned()
            .or_else(|| latest.get("owner_epoch").cloned())
        {
            incoming_obj.insert("owner_epoch".to_string(), epoch);
        }
        return;
    }
    for key in ["team_owner", "leader_receiver", "owner_epoch"] {
        match latest.get(key) {
            Some(value) => {
                incoming_obj.insert(key.to_string(), value.clone());
            }
            None => {
                incoming_obj.remove(key);
            }
        }
    }
}

fn preserve_latest_endpoint_convergence_fields(incoming: &mut Value, latest: &Value) {
    if !latest_has_preferable_endpoint_convergence(incoming, latest) {
        return;
    }
    let Some(incoming_obj) = incoming.as_object_mut() else {
        return;
    };
    for key in [
        "tmux_endpoint",
        "tmux_socket",
        "tmux_socket_source",
        "topology_convergence",
    ] {
        if let Some(value) = latest.get(key).filter(|value| json_truthy(value)) {
            incoming_obj.insert(key.to_string(), value.clone());
        }
    }
}

fn latest_has_preferable_endpoint_convergence(incoming: &Value, latest: &Value) -> bool {
    if latest
        .get("topology_convergence")
        .and_then(|marker| marker.get("status"))
        .and_then(Value::as_str)
        != Some("converged")
    {
        return false;
    }
    let latest_epoch =
        endpoint_convergence_epoch(latest).unwrap_or_else(|| ownership_epoch(latest));
    let incoming_epoch =
        endpoint_convergence_epoch(incoming).unwrap_or_else(|| ownership_epoch(incoming));
    if latest_epoch < incoming_epoch {
        return false;
    }
    !incoming.get("topology_convergence").is_some_and(|marker| {
        marker.get("status").and_then(Value::as_str) == Some("converged")
            && marker
                .get("owner_epoch")
                .and_then(Value::as_u64)
                .is_some_and(|epoch| epoch >= latest_epoch)
    })
}

fn endpoint_convergence_epoch(state: &Value) -> Option<u64> {
    state
        .get("topology_convergence")
        .and_then(|marker| marker.get("owner_epoch"))
        .and_then(Value::as_u64)
}

fn latest_has_preferable_ownership(
    incoming: &Value,
    latest: &Value,
    receiver_update_authoritative: bool,
) -> bool {
    let latest_epoch = ownership_epoch(latest);
    let incoming_epoch = ownership_epoch(incoming);
    if latest_epoch > incoming_epoch {
        return true;
    }
    latest_epoch == incoming_epoch
        && !receiver_update_authoritative
        && (ownership_attached(latest) || !ownership_attached(incoming))
}

fn ownership_epoch(state: &Value) -> u64 {
    state
        .get("owner_epoch")
        .and_then(Value::as_u64)
        .or_else(|| {
            state
                .get("team_owner")
                .and_then(|owner| owner.get("owner_epoch"))
                .and_then(Value::as_u64)
        })
        .or_else(|| {
            state
                .get("leader_receiver")
                .and_then(|receiver| receiver.get("owner_epoch"))
                .and_then(Value::as_u64)
        })
        .unwrap_or(0)
}

fn ownership_attached(state: &Value) -> bool {
    ["leader_receiver", "team_owner"].into_iter().any(|key| {
        state
            .get(key)
            .and_then(|value| value.get("pane_id"))
            .and_then(Value::as_str)
            .is_some_and(|pane| !pane.is_empty() && pane != "__team_agent_unbound__")
    })
}

#[allow(clippy::too_many_arguments)]
fn merge_agent_projection(
    projection: &str,
    incoming_agents: Option<&mut Value>,
    latest_agents: Option<&Value>,
    deleted_agent_ids: &BTreeSet<String>,
    skip_capture_backfill: bool,
    skip_capture_backfill_agent_ids: &BTreeSet<String>,
    topology_update_agent_ids: &BTreeSet<String>,
    // 0.5.26 (`.team/artifacts/stale-team-saveconflict-locate.md` §7.3):
    // whether the containing team is a live protection target.
    // - `None`: top-level projection — historical behavior, protect on truthy topology.
    // - `Some(true)`: per-team merge for a canonical-alive team — protect.
    // - `Some(false)`: per-team merge for a shutdown/legacy-stopped team —
    //   the merge must NOT protect stale topology so a live sibling's write
    //   can go through.
    team_alive: Option<bool>,
    seat_merge: SeatMerge,
) -> Result<(), StateError> {
    let Some(incoming_agents) = incoming_agents else {
        return Ok(());
    };
    let Some(incoming_map) = incoming_agents.as_object_mut() else {
        return Ok(());
    };
    let Some(latest_map) = latest_agents.and_then(Value::as_object) else {
        return Ok(());
    };
    for (agent_id, latest_agent) in latest_map {
        if deleted_agent_ids.contains(agent_id) {
            continue;
        }
        // A bounded lifecycle writer owns only its declared seats. Peer
        // snapshots cannot replace newer captures or pending reservations,
        // even when their physical topology has not changed.
        if !topology_update_agent_ids.is_empty() && !topology_update_agent_ids.contains(agent_id) {
            incoming_map.insert(agent_id.clone(), latest_agent.clone());
            continue;
        }
        let tombstoned_for_projection =
            seat_merge == SeatMerge::DiscardSession && skip_capture_backfill && skip_capture_backfill_agent_ids.contains(agent_id);
        let fork_target = seat_merge == SeatMerge::KeepForkTargets
            && latest_agent
                .get("forked_from")
                .and_then(Value::as_str)
                .is_some_and(|source| !source.is_empty());
        match incoming_map.entry(agent_id.clone()) {
            serde_json::map::Entry::Vacant(slot) => {
                // Omission by an ordinary/stale writer cannot retire a stopped
                // seat or discard its resume metadata. Explicit RemoveAgent
                // has already been admitted through deleted_agent_ids above.
                if crate::state::projection::agent_explicit_stop(latest_agent) {
                    slot.insert(latest_agent.clone());
                    continue;
                }
                if fork_target {
                    slot.insert(latest_agent.clone());
                    continue;
                }
                if topology_update_agent_ids.contains(agent_id) {
                    continue;
                }
                if !tombstoned_for_projection
                    && latest_has_protected_live_topology(latest_agent, team_alive)
                {
                    // A lifecycle-authoritative writer may have loaded its whole
                    // projection before this peer finalized. Preserve the complete
                    // latest peer row rather than treating that untouched omission
                    // as an intentional delete. Ordinary saves (with no topology
                    // authority) retain the conflict so omission cannot clobber a
                    // live row.
                    if !topology_update_agent_ids.is_empty() {
                        slot.insert(latest_agent.clone());
                        continue;
                    }
                    return Err(save_conflict(
                        projection,
                        agent_id,
                        live_topology_fields(latest_agent),
                    ));
                }
                if let Some(stub) = roster_stub(latest_agent) {
                    slot.insert(stub);
                }
            }
            serde_json::map::Entry::Occupied(mut existing) => {
                if !topology_update_agent_ids.contains(agent_id) {
                    if crate::state::projection::agent_explicit_stop(latest_agent) {
                        *existing.get_mut() = latest_agent.clone();
                        continue;
                    }
                    if let Some(marker) = latest_agent.get("explicit_stop") {
                        if let Some(row) = existing.get_mut().as_object_mut() {
                            row.insert("explicit_stop".into(), marker.clone());
                        }
                    }
                }
                if !tombstoned_for_projection && !topology_update_agent_ids.contains(agent_id) {
                    let fields = topology_conflict_fields(existing.get(), latest_agent, team_alive);
                    if !fields.is_empty() {
                        if fork_target {
                            preserve_latest_topology(existing.get_mut(), latest_agent);
                        } else if !topology_update_agent_ids.is_empty()
                            && lifecycle_peer_snapshot_is_stale(existing.get(), latest_agent)
                        {
                            // A lifecycle writer may have loaded a complete
                            // peer row before that peer finalized. Its own
                            // topology authority is limited to the IDs it
                            // explicitly reports; preserve the latest peer
                            // row instead of surfacing a stale self-conflict.
                            preserve_latest_topology(existing.get_mut(), latest_agent);
                        } else if lifecycle_placeholder(existing.get()) {
                            preserve_latest_topology(existing.get_mut(), latest_agent);
                        } else {
                            return Err(save_conflict(projection, agent_id, fields));
                        }
                    }
                }
                if !skip_capture_backfill || !skip_capture_backfill_agent_ids.contains(agent_id) {
                    backfill_capture_fields(existing.get_mut(), latest_agent);
                }
            }
        }
    }
    Ok(())
}

fn lifecycle_placeholder(agent: &Value) -> bool {
    matches!(
        agent.get("status").and_then(Value::as_str),
        Some("reserved" | "starting")
    )
}

fn lifecycle_peer_snapshot_is_stale(incoming: &Value, latest: &Value) -> bool {
    // A save that omitted a not-yet-spawned peer can carry roster_stub's
    // metadata-only row into a later save. It has neither status nor epoch;
    // it must not conflict with the peer that has since started.
    if incoming.get("status").is_none_or(Value::is_null)
        && live_topology_fields(incoming).is_empty()
        && latest.get("status").and_then(Value::as_str) == Some("running")
    {
        return true;
    }
    // A concurrent clone/restart can have promoted its peer to `running`
    // while its capture tuple is still pending.  That row is still a
    // lifecycle snapshot, not a completed topology observation; preserving
    // the latest peer avoids making the concurrent writer lose on a pane
    // binding it never owned.  A completed row remains epoch-ordered below,
    // so a newer/equal completed topology still conflicts.
    if incoming
        .get("_pending_session_id")
        .and_then(Value::as_str)
        .is_some_and(|session| !session.is_empty())
    {
        return true;
    }
    let Some(incoming_epoch) = incoming.get("spawn_epoch").and_then(Value::as_u64) else {
        return false;
    };
    let Some(latest_epoch) = latest.get("spawn_epoch").and_then(Value::as_u64) else {
        return false;
    };
    incoming_epoch < latest_epoch
}

fn preserve_latest_topology(incoming: &mut Value, latest: &Value) {
    let Some(incoming) = incoming.as_object_mut() else {
        return;
    };
    // A stale add/clone writer can carry a placeholder row (`starting`) after
    // a peer has completed its spawn. Preserve the completed lifecycle and
    // capture tuple together with topology; otherwise a later peer save can
    // regress the finalized row back to `starting` while returning success.
    if latest.get("status").and_then(Value::as_str) == Some("running") {
        // The finalized row is authoritative as a whole. Copying a hand-picked
        // field list can leave stale capture/metadata keys from the placeholder
        // and is not equivalent to preserving the peer that already finalized.
        *incoming = latest.as_object().cloned().unwrap_or_default();
        return;
    }
    for field in LIVE_TOPOLOGY_FIELDS {
        if let Some(value) = latest.get(field).filter(|value| json_truthy(value)) {
            incoming.insert(field.to_string(), value.clone());
        }
    }
}

fn save_conflict(projection: &str, agent_id: &str, fields: Vec<&'static str>) -> StateError {
    StateError::SaveConflict(format!(
        "agent_id={agent_id} projection={projection} conflicting_fields={}",
        fields.join(",")
    ))
}

/// 0.5.26 (`.team/artifacts/stale-team-saveconflict-locate.md` §7.3):
/// 谓词收敛。原 `latest_has_live_topology` 只看 topology 字段真值,现改为:
/// - 若上层告知 `team_alive=Some(false)` → 死队,永不 protect;
/// - 若 latest 的 agent.status 是终态(stopped/dead/…)→ 永不 protect;
/// - 否则维持原判据(topology 字段真值 → protect)。
///
/// 保守设计:top-level 传 `None` 时行为与 0.5.25 前完全一致(仅看 topology
/// 真值),避免影响 F0-1/F0-2/E6 已通契约。
fn latest_has_protected_live_topology(agent: &Value, team_alive: Option<bool>) -> bool {
    if team_alive == Some(false) {
        return false;
    }
    if let Some(status) = agent.get("status").and_then(Value::as_str) {
        if crate::state::projection::agent_status_is_terminal(status) {
            return false;
        }
    }
    LIVE_TOPOLOGY_FIELDS
        .iter()
        .any(|field| agent.get(field).is_some_and(json_truthy))
}

fn live_topology_fields(agent: &Value) -> Vec<&'static str> {
    LIVE_TOPOLOGY_FIELDS
        .iter()
        .copied()
        .filter(|field| agent.get(*field).is_some_and(json_truthy))
        .collect()
}

fn topology_conflict_fields(
    incoming_agent: &Value,
    latest_agent: &Value,
    team_alive: Option<bool>,
) -> Vec<&'static str> {
    // 0.5.26 (§7.3): 若被守卫的 team 已死 / agent 处终态,不再报 topology
    // 冲突,允许活队 sibling write 通过。
    if !latest_has_protected_live_topology(latest_agent, team_alive) {
        return Vec::new();
    }
    let latest_live = live_topology_fields(latest_agent);
    if latest_live.is_empty() {
        return Vec::new();
    }
    latest_live
        .into_iter()
        .filter(|field| incoming_agent.get(*field) != latest_agent.get(*field))
        .collect()
}

fn roster_stub(latest_agent: &Value) -> Option<Value> {
    let latest = latest_agent.as_object()?;
    let mut stub = serde_json::Map::new();
    for field in ROSTER_STUB_ALLOWLIST {
        if let Some(value) = latest.get(field).filter(|value| !value.is_null()) {
            stub.insert(field.to_string(), value.clone());
        }
    }
    (!stub.is_empty()).then(|| Value::Object(stub))
}

/// 0.4.6 tuple-atomic backfill (restart-persist-capture-contract-audit.md):
/// the authoritative session tuple is `session_id + rollout_path +
/// captured_at + captured_via`. `attribution_confidence` is metadata on
/// that tuple. Persist may preserve an already-complete tuple across stale
/// saves, but it must NEVER:
///   * synthesise a partial tuple (e.g. copy `session_id` while the other
///     three are absent — this caused bug-045 by resurrecting an
///     intentionally cleared session id);
///   * mix tuple fields across two different session_ids (one writer's
///     `session_id` glued to another writer's `rollout_path`);
///   * create non-null session truth where none existed.
///
/// Rules:
///   1. If LATEST has a complete tuple AND INCOMING has the same `session_id`
///      (or null), backfill the full tuple together — concurrent capture
///      protection (A0/R2).
///   2. If LATEST has a complete tuple AND INCOMING has a DIFFERENT non-null
///      `session_id`, copy nothing (incoming is a different worker session
///      identity; the latest tuple belongs to the previous identity).
///   3. If LATEST tuple is INCOMPLETE (any of the 4 fields null), copy
///      nothing for the tuple. An incomplete latest tuple is not
///      authoritative truth, so persist cannot use it as backfill source.
///   4. `attribution_confidence` rides with the tuple (copied iff tuple
///      backfill fires).
fn backfill_capture_fields(incoming_agent: &mut Value, latest_agent: &Value) {
    const TUPLE_FIELDS: [&str; 4] = ["session_id", "rollout_path", "captured_at", "captured_via"];
    let Some(incoming_row) = incoming_agent.as_object_mut() else {
        return;
    };
    // Rule 3: latest tuple must be COMPLETE to be a backfill source.
    let latest_complete = TUPLE_FIELDS
        .iter()
        .all(|field| latest_agent.get(field).is_some_and(|v| !v.is_null()));
    if !latest_complete {
        return;
    }
    // S1-CAPTURE-001 (0.4.8) Rule 5: a fresh restart marker (`_pending_session_id`
    // present on incoming) signals the worker just respawned and the prior
    // tuple was intentionally cleared. The capture scanner is the only path
    // permitted to promote `_pending_session_id` into the authoritative tuple
    // after it confirms backing. Persist-side backfill MUST NOT revive the
    // latest tuple in this state — doing so resurrects the previous worker's
    // session/rollout pair and delivered tokens land in the OLD transcript
    // (the leader/unassigned mis-attribution surfaced in S1-CAPTURE-001 gate
    // evidence). Refuse backfill regardless of whether incoming session_id
    // is null vs latest's value: the pending marker is authoritative intent.
    let incoming_pending = incoming_row
        .get("_pending_session_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    if incoming_pending.is_some() {
        return;
    }
    // Rule 2: incoming carries a DIFFERENT non-null session_id → do not mix.
    let incoming_session = incoming_row.get("session_id").and_then(Value::as_str);
    let latest_session = latest_agent.get("session_id").and_then(Value::as_str);
    if let Some(inc) = incoming_session {
        if Some(inc) != latest_session {
            return;
        }
    }
    // Rule 1 + 4: copy the full tuple together (only fields incoming has as
    // null/missing) plus attribution_confidence.
    for field in TUPLE_FIELDS
        .iter()
        .copied()
        .chain(std::iter::once("attribution_confidence"))
    {
        if incoming_row.get(field).is_none_or(Value::is_null) {
            if let Some(value) = latest_agent.get(field).filter(|value| !value.is_null()) {
                incoming_row.insert(field.to_string(), value.clone());
            }
        }
    }
}

fn same_runtime_projection(left: &Value, right: &Value) -> bool {
    let left_session = left.get("session_name").and_then(Value::as_str);
    let right_session = right.get("session_name").and_then(Value::as_str);
    if left_session.is_some() && right_session.is_some() && left_session != right_session {
        return false;
    }
    let left_team = active_team_key(left);
    let right_team = active_team_key(right);
    if left_team.is_some() && right_team.is_some() && left_team != right_team {
        return false;
    }
    true
}

fn active_team_key(state: &Value) -> Option<String> {
    state
        .get("active_team_key")
        .and_then(Value::as_str)
        .filter(|team| !team.is_empty() && *team != "current")
        .map(str::to_string)
}

/// `_self_heal_runtime_state`:重建 inode(heal-tmp + backup-rename),绝不 in-place truncate。
fn self_heal(
    workspace: &Path,
    path: &Path,
    payload: &str,
    state: &Value,
    attempts_used: usize,
    original_exc: &io::Error,
) -> Result<(), StateError> {
    let event_log = EventLog::new(workspace);
    let heal_tmp = unique_tmp(path, "heal.tmp");
    let name = path
        .file_name()
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    let backup = path.with_file_name(format!("{name}.bak.{}", std::process::id()));
    let mut backup_created = false;

    let outcome: io::Result<()> = (|| {
        std::fs::write(&heal_tmp, payload.as_bytes())?;
        match atomic_replace(path, &backup) {
            Ok(()) => backup_created = true,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {} // 原 state 不存在 → 无需备份
            Err(e) => return Err(e),
        }
        atomic_replace(&heal_tmp, path)
    })();
    let _ = std::fs::remove_file(&heal_tmp); // finally

    match outcome {
        Ok(()) => {
            cache_set(path, state);
            let _ = event_log.write(
                "runtime.state.self_healed",
                json!({
                    "inode_rebuilt": true,
                    "attempts_used": attempts_used,
                    "replace_retries": attempts_used.saturating_sub(1),
                }),
            );
            Ok(())
        }
        Err(e) => {
            if backup_created {
                if let Err(restore) = atomic_replace(&backup, path) {
                    let _ = event_log.write(
                        "runtime.state.self_heal_restore_failed",
                        json!({"error": restore.to_string()}),
                    );
                }
            }
            let _ = event_log.write(
                "runtime.state.save_failed",
                json!({
                    "phase": "save_runtime_state",
                    "final_errno": e.raw_os_error().or_else(|| original_exc.raw_os_error()),
                    "error": e.to_string(),
                    "retries_used": attempts_used.saturating_sub(1),
                }),
            );
            Err(StateError::SaveFailed(e.to_string()))
        }
    }
}

///
/// `load_runtime_state`(本 slice 最小:读+parse+缓存;normalize/migration 待 identity slice)。
/// `normalize_agent_session_state`(`state.py:45`):为每个 agent dict 的 SESSION_STATE_FIELDS
/// setdefault None(缺则末尾插)。
fn normalize_agent_session_state(state: &mut Value) {
    let Some(agents) = state.get_mut("agents").and_then(Value::as_object_mut) else {
        return;
    };
    for agent_state in agents.values_mut() {
        if let Some(obj) = agent_state.as_object_mut() {
            for field in SESSION_STATE_FIELDS {
                obj.entry(field.to_string()).or_insert(Value::Null);
            }
        }
    }
}

///
/// `_migrate_active_team_key`(`state.py:73`,0.2.6 Family B C6):legacy state 缺 active_team_key
/// 时 seed 一次。返回是否有改动。
///
/// 注:Python `seed if seed in teams or not teams else seed` 两支均为 `seed`(死三元),
/// 此处直接 `= seed`,与可观测行为一致。
fn migrate_active_team_key(state: &mut Value) -> bool {
    if state
        .as_object()
        .is_some_and(|o| o.contains_key("active_team_key"))
    {
        return false;
    }
    let teams_is_dict = state.get("teams").is_some_and(Value::is_object);
    let teams_len = state
        .get("teams")
        .and_then(Value::as_object)
        .map_or(0, serde_json::Map::len);
    if state.get("session_name").is_some_and(json_truthy) {
        let seed = team_state_key(state);
        if let Some(o) = state.as_object_mut() {
            o.insert("active_team_key".to_string(), Value::String(seed));
        }
        return true;
    }
    if teams_is_dict && teams_len == 1 {
        let first = state
            .get("teams")
            .and_then(Value::as_object)
            .and_then(|t| t.keys().next().cloned());
        if let (Some(k), Some(o)) = (first, state.as_object_mut()) {
            o.insert("active_team_key".to_string(), Value::String(k));
        }
        return true;
    }
    if let Some(o) = state.as_object_mut() {
        o.insert("active_team_key".to_string(), Value::Null);
    }
    true
}

///
/// RM-039-STAT-001 second-round compat normalizer (architect verdict
/// 2026-06-22). When `active_team_key` names an existing `teams` entry
/// but root `team_key` is missing, set root `team_key = active_team_key`
/// (and mirror it into `teams[active_team_key].team_key` for callers
/// that read the team-scoped slot). This keeps the cascade in
/// `state::projection::team_state_key` honest: the first branch
/// (`state.team_key`) now matches what `active_team_key` says, so
/// coordinator tick's `save_team_scoped_state` writes activity to the
/// SAME teams entry the status selector later reads.
///
/// Narrow on purpose:
///   * Returns `false` (no-op) when root `team_key` already exists,
///     even if it disagrees with `active_team_key`. Conflict cases
///     stay observable; we don't silently rewrite.
///   * Returns `false` when `active_team_key` is null/empty.
///   * Returns `false` when `teams[active_team_key]` does not exist.
///   * Does NOT touch any other field (no generic deep merge).
///
/// Returns `true` if state was mutated and the caller should persist.
fn migrate_team_key_to_match_active_team(state: &mut Value) -> bool {
    let Some(obj) = state.as_object() else {
        return false;
    };
    let already_has_root = obj
        .get("team_key")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty());
    if already_has_root {
        return false;
    }
    let active = match obj.get("active_team_key").and_then(Value::as_str) {
        Some(s) if !s.is_empty() => s.to_string(),
        _ => return false,
    };
    let teams_has_active = obj
        .get("teams")
        .and_then(Value::as_object)
        .is_some_and(|teams| teams.contains_key(&active));
    if !teams_has_active {
        return false;
    }
    let Some(obj_mut) = state.as_object_mut() else {
        return false;
    };
    obj_mut.insert("team_key".to_string(), Value::String(active.clone()));
    // Mirror inside teams[active] so any code reading the team-scoped
    // slot sees the same canonical key. Skip if the entry isn't an
    // object (defensive — should always be).
    if let Some(team_entry) = obj_mut
        .get_mut("teams")
        .and_then(Value::as_object_mut)
        .and_then(|teams| teams.get_mut(&active))
        .and_then(Value::as_object_mut)
    {
        let needs_team_key = team_entry
            .get("team_key")
            .and_then(Value::as_str)
            .map(|s| s != active)
            .unwrap_or(true);
        if needs_team_key {
            team_entry.insert("team_key".to_string(), Value::String(active));
        }
    }
    true
}

/// Undo a provisional launch under the same lock as all state writers. If
/// siblings changed in the meantime, remove only the failed team's delta.
pub(crate) fn rollback_new_team(workspace: &Path, team: &str, previous: Option<&[u8]>) -> Result<(), StateError> {
    let path = runtime_state_path(workspace);
    let _lock = RuntimeLock::acquire(workspace, "state-save", 2.0)?;
    let current = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    if Some(current.as_slice()) == previous { return Ok(()); }
    let mut latest: Value = serde_json::from_slice(&current)?;
    let before: Value = previous.map(serde_json::from_slice).transpose()?.unwrap_or_else(|| json!({}));
    let Some(teams) = latest["teams"].as_object_mut() else { return Ok(()) };
    if let Some(original) = before["teams"].get(team) {
        teams.insert(team.to_owned(), original.clone());
    } else {
        teams.remove(team);
    }
    let teams = teams.clone();
    let active = latest["active_team_key"].as_str().unwrap_or("");
    if active == team && before["teams"].as_object().cloned().unwrap_or_default() == teams {
        // No sibling update: restore even the previous serialization.
        if let Some(bytes) = previous {
            let tmp = unique_tmp(&path, "rollback");
            std::fs::write(&tmp, bytes)?;
            let result = atomic_replace(&tmp, &path);
            let _ = std::fs::remove_file(tmp);
            result?;
            cache_set(&path, &before);
        } else {
            std::fs::remove_file(&path)?;
            if let Ok(mut cache) = RECENT_DOCUMENTS.lock() { cache.retain(|(p, _)| p != &path); }
        }
    } else {
        if active == team {
            latest = before;
            latest["teams"] = Value::Object(teams);
            if let Some(active) = latest["active_team_key"].as_str().filter(|k| latest["teams"][*k].is_object()) {
                latest = crate::state::projection::project_top_level_view(&latest, active);
            }
        }
        write_state_under_lock(workspace, &path, &latest)?;
    }
    Ok(())
}

fn recover_runtime_projection(workspace: &Path) -> Result<Option<Value>, StateError> {
    crate::station::projection::read_workspace(workspace)
        .map_err(|message| StateError::Io(io::Error::other(message)))
}

fn decode_runtime_projection(workspace: &Path, text: &str) -> Result<Value, StateError> {
    match serde_json::from_str(text) {
        Ok(state) => Ok(state),
        Err(error) => recover_runtime_projection(workspace)?.ok_or(StateError::Json(error)),
    }
}

pub fn load_runtime_state(workspace: &Path) -> Result<Value, StateError> {
    let path = runtime_state_path(workspace);
    if !path.exists() {
        if let Some(projected) = recover_runtime_projection(workspace)? {
            return Ok(projected);
        }
        return Ok(
            json!({"agents": {}, "tasks": [], "session_name": null, "active_team_key": null}),
        );
    }
    let text = std::fs::read_to_string(&path)?;
    let mut state = decode_runtime_projection(workspace, &text)?;
    normalize_agent_session_state(&mut state);
    if state.get("station_projection").and_then(Value::as_bool) == Some(true) {
        // Reads do not repair a torn compatibility file or migrate C4 records.
        return Ok(state);
    }
    let mut changed = migrate_state_identity(&mut state, &SystemEnv, workspace)?;
    if migrate_active_team_key(&mut state) {
        changed = true;
    }
    // RM-039-STAT-001 second-round compat (architect verdict 2026-06-22):
    // for states written before the launch-side `team_key` fix landed,
    // promote `active_team_key` into root `team_key` so coordinator tick
    // and status selector agree on which `teams` entry to read/write.
    if migrate_team_key_to_match_active_team(&mut state) {
        changed = true;
    }
    if changed {
        save_runtime_state(workspace, &state)?;
    } else {
        // Keep optimistic no-op saves coherent with the latest read, even if a
        // different process wrote the document since our last save.
        cache_set(&path, &state);
    }
    Ok(state)
}

pub(crate) fn load_runtime_state_without_migrations(workspace: &Path) -> Result<Value, StateError> {
    let path = runtime_state_path(workspace);
    if !path.exists() {
        if let Some(projected) = recover_runtime_projection(workspace)? {
            return Ok(projected);
        }
        return Ok(
            json!({"agents": {}, "tasks": [], "session_name": null, "active_team_key": null}),
        );
    }
    let text = std::fs::read_to_string(&path)?;
    let mut state = decode_runtime_projection(workspace, &text)?;
    normalize_agent_session_state(&mut state);
    Ok(state)
}

/// Run a read-only callback while holding the canonical `state-save` lock.
/// Unlike `load_runtime_state`, this helper performs no migration, cache
/// update, or write. A missing state file is represented as `None` so callers
/// can conservatively retain derived indexes during workspace unavailability.
pub(crate) fn with_runtime_state_lock_without_migrations<T>(
    workspace: &Path,
    callback: impl FnOnce(Option<Value>) -> T,
) -> Result<T, StateError> {
    let path = runtime_state_path(workspace);
    if !path.exists() {
        return Ok(callback(None));
    }
    let _lock = RuntimeLock::acquire(workspace, "state-save", 2.0)?;
    let state = match std::fs::read_to_string(&path) {
        Ok(text) => Some(decode_runtime_projection(workspace, &text)?),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    Ok(callback(state))
}

/// Select the same migrated view as a normal load without committing its sibling migrations.
pub(crate) fn select_claim_state(workspace: &Path, team: &str) -> Result<Value, StateError> {
    resolve_claim_scope(workspace, Some(team)).map(|scope| scope.state)
}

pub(crate) fn resolve_claim_scope(
    workspace: &Path,
    team: Option<&str>,
) -> Result<super::projection::TeamScopeResolution, StateError> {
    let exists = runtime_state_path(workspace).exists();
    let mut state = load_runtime_state_without_migrations(workspace)?;
    if exists && state.get("station_projection").and_then(Value::as_bool) != Some(true) {
        migrate_state_identity(&mut state, &SystemEnv, workspace)?;
        migrate_active_team_key(&mut state);
        migrate_team_key_to_match_active_team(&mut state);
    }
    super::projection::resolve_runtime_team_scope_loaded(state, team)
}

#[cfg(test)]
pub(super) mod tests {
    #![allow(clippy::unwrap_used, clippy::panic, clippy::expect_used)]
    use super::*;
    use std::sync::atomic::AtomicU32;

    // Test-only raw writer; retire with its two callers in Train 2.
pub(crate) fn save_runtime_state_without_migrations(
    workspace: &Path,
    state: &Value,
) -> Result<(), StateError> {
    let path = runtime_state_path(workspace);
    // Raw writers share the canonical lock so readers/pruners cannot race
    // a restore write through a parallel lock namespace.
    let _lock = RuntimeLock::acquire(workspace, "state-save", 2.0)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let payload = serde_json::to_string_pretty(state)?;
    std::fs::write(&path, payload.as_bytes())?;
    cache_set(&path, state);
    Ok(())
}

    #[test]
    fn endpoint_convergence_invalidation_requires_fresh_endpoint_and_dead_same_cohort() {
        let mut latest = serde_json::json!({
            "tmux_endpoint":"old-socket", "owner_epoch":1,
            "agents":{"worker":{"pane_id":"%1","pane_pid":4294967294u32,"spawn_epoch":1}}
        });
        let mut incoming = latest.clone();
        incoming["tmux_endpoint"] = serde_json::json!("new-socket");
        incoming["topology_convergence"] = serde_json::json!({
            "status":"converged","old_tmux_endpoint":"old-socket","new_tmux_endpoint":"new-socket"
        });
        incoming["agents"]["worker"].as_object_mut().unwrap().remove("pane_id");
        assert_eq!(endpoint_convergence_invalidated_agents(&incoming, &latest, true), BTreeSet::from(["worker".into()]));
        assert!(endpoint_convergence_invalidated_agents(&incoming, &latest, false).is_empty());
        latest["tmux_endpoint"] = serde_json::json!("new-socket");
        assert!(endpoint_convergence_invalidated_agents(&incoming, &latest, true).is_empty());
        latest["tmux_endpoint"] = serde_json::json!("old-socket");
        latest["agents"]["worker"]["spawn_epoch"] = serde_json::json!(2);
        assert!(endpoint_convergence_invalidated_agents(&incoming, &latest, true).is_empty());
        latest["agents"]["worker"]["spawn_epoch"] = serde_json::json!(1);
        latest["agents"]["worker"]["pane_pid"] = serde_json::json!(std::process::id());
        incoming["agents"]["worker"]["pane_pid"] = latest["agents"]["worker"]["pane_pid"].clone();
        assert!(endpoint_convergence_invalidated_agents(&incoming, &latest, true).is_empty());
    }

    static SEQ: AtomicU32 = AtomicU32::new(0);
    fn temp_ws() -> PathBuf {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let ws = std::env::temp_dir().join(format!("ta_rs_state_{}_{}", std::process::id(), n));
        std::fs::create_dir_all(&ws).unwrap();
        ws
    }
    fn read_events(ws: &Path) -> Vec<Value> {
        EventLog::new(ws).tail(50).unwrap()
    }
    fn count_event(ws: &Path, name: &str) -> usize {
        read_events(ws)
            .iter()
            .filter(|e| e["event"] == json!(name))
            .count()
    }
    // per-call-index 故障计划:plan[i] = 第 i 次 atomic_replace 的 errno(0=成功)。
    fn set_fault_plan(plan: &[i32]) {
        FAULT_PLAN.with(|p| *p.borrow_mut() = plan.to_vec());
        FAULT_IDX.with(|c| c.set(0));
    }
    fn clear_fault() {
        set_fault_plan(&[]);
    }
    fn get_event(ws: &Path, name: &str) -> Value {
        read_events(ws)
            .into_iter()
            .find(|e| e["event"] == json!(name))
            .unwrap_or(Value::Null)
    }
    fn read_state(ws: &Path) -> Value {
        serde_json::from_str(&std::fs::read_to_string(runtime_state_path(ws)).unwrap()).unwrap()
    }
    fn write_state(ws: &Path, state: &Value) {
        std::fs::create_dir_all(runtime_dir(ws)).unwrap();
        std::fs::write(
            runtime_state_path(ws),
            serde_json::to_string_pretty(state).unwrap(),
        )
        .unwrap();
    }
    fn bak_files(ws: &Path) -> Vec<PathBuf> {
        let dir = runtime_dir(ws);
        std::fs::read_dir(&dir)
            .map(|rd| {
                rd.filter_map(std::result::Result::ok)
                    .map(|e| e.path())
                    .filter(|p| {
                        p.file_name()
                            .is_some_and(|n| n.to_string_lossy().contains(".bak."))
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    // 字节对拍:state-rich.json 经 to_string_pretty 字节 == Python json.dumps(indent=2, ensure_ascii=False)。
    #[test]
    fn state_json_byte_parity_with_python_indent2() {
        let fixture = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../snapshot/fixtures/bug_084_state_resilience/state-rich.json"
        ));
        let canonical = include_str!("testdata/state-rich.canonical.json");
        let v: Value = serde_json::from_str(fixture).unwrap();
        assert_eq!(
            serde_json::to_string_pretty(&v).unwrap(),
            canonical,
            "state.json 序列化未字节对齐 Python indent=2"
        );
    }

    #[test]
    fn save_writes_atomically_and_caches() {
        let ws = temp_ws();
        let state =
            json!({"session_name":"t","agents":{"a":{"agent_id":"a"}},"active_team_key":"t"});
        save_runtime_state(&ws, &state).unwrap();
        let on_disk = std::fs::read_to_string(runtime_state_path(&ws)).unwrap();
        assert_eq!(on_disk, serde_json::to_string_pretty(&state).unwrap());
        assert!(!on_disk.ends_with('\n'), "无尾换行(对齐 json.dumps)");
        // deep-equal 缓存早返回:再 save 相同 state 不应改文件 mtime 行为(此处验返回 Ok 且无错)。
        save_runtime_state(&ws, &state).unwrap();
    }

    #[test]
    fn deep_equal_cache_early_returns() {
        let ws = temp_ws();
        let state = json!({"x":1});
        save_runtime_state(&ws, &state).unwrap();
        // 删掉文件;若缓存早返回生效,save 相同 state 不会重建文件。
        std::fs::remove_file(runtime_state_path(&ws)).unwrap();
        save_runtime_state(&ws, &state).unwrap();
        assert!(
            !runtime_state_path(&ws).exists(),
            "deep-equal 命中缓存 → 未重写(文件仍不存在)"
        );
    }

    // bug-084 核心:EACCES 重试 3 次(有界退避)→ self-heal 成功 + 事件**字段精确**。
    #[test]
    fn retryable_eacces_retries_then_self_heals() {
        let ws = temp_ws();
        save_runtime_state(&ws, &json!({"v":1})).unwrap(); // 原 state(供 self-heal backup-rename)
        let s2 = json!({"v":2});
        set_fault_plan(&[libc::EACCES, libc::EACCES, libc::EACCES, libc::EACCES]); // loop 4 失败,heal 的 2 次 replace 成功
        save_runtime_state(&ws, &s2).unwrap();
        clear_fault();
        assert_eq!(read_state(&ws), s2, "inode 重建,文件为 s2");
        // 事件序列 + 字段精确。
        let retries: Vec<_> = read_events(&ws)
            .into_iter()
            .filter(|e| e["event"] == json!("runtime.state.save_retry"))
            .collect();
        assert_eq!(retries.len(), 3, "3 次重试");
        assert_eq!(retries[0]["attempt"], json!(1));
        assert_eq!(retries[0]["errno_name"], json!("EACCES"));
        assert_eq!(retries[2]["attempt"], json!(3));
        let healed = get_event(&ws, "runtime.state.self_healed");
        assert_eq!(healed["inode_rebuilt"], json!(true));
        assert_eq!(healed["attempts_used"], json!(4));
        assert_eq!(healed["replace_retries"], json!(3));
    }

    // EPERM / EBUSY 也是 retryable(不只 EACCES)。
    #[test]
    fn eperm_and_ebusy_are_retryable() {
        for (errno, name) in [(libc::EPERM, "EPERM"), (libc::EBUSY, "EBUSY")] {
            let ws = temp_ws();
            save_runtime_state(&ws, &json!({"v":1})).unwrap();
            set_fault_plan(&[errno, errno, errno, errno]);
            save_runtime_state(&ws, &json!({"v":2})).unwrap();
            clear_fault();
            assert_eq!(read_state(&ws), json!({"v":2}));
            assert_eq!(count_event(&ws, "runtime.state.self_healed"), 1);
            assert_eq!(
                get_event(&ws, "runtime.state.save_retry")["errno_name"],
                json!(name)
            );
        }
    }

    // 非 retryable(ENOSPC)→ 不重试、不 self-heal,直接 Err。
    #[test]
    fn non_retryable_enospc_raises_without_self_heal() {
        let ws = temp_ws();
        set_fault_plan(&[libc::ENOSPC]);
        let r = save_runtime_state(&ws, &json!({"v":9}));
        clear_fault();
        assert!(matches!(r, Err(StateError::Io(_))), "ENOSPC 直接 raise");
        assert_eq!(count_event(&ws, "runtime.state.self_healed"), 0);
        assert_eq!(count_event(&ws, "runtime.state.save_retry"), 0);
    }

    // 重试边界:恰 3 次重试,第 4 次(attempt 3)成功 → 无 self-heal。钉死 0..=delays.len() 的 off-by-one。
    #[test]
    fn retry_boundary_exactly_three_then_succeeds() {
        let ws = temp_ws();
        set_fault_plan(&[libc::EACCES, libc::EACCES, libc::EACCES]); // 前 3 失败,第 4 次成功
        save_runtime_state(&ws, &json!({"v":7})).unwrap();
        clear_fault();
        assert_eq!(read_state(&ws), json!({"v":7}));
        assert_eq!(count_event(&ws, "runtime.state.save_retry"), 3);
        assert_eq!(
            count_event(&ws, "runtime.state.self_healed"),
            0,
            "未触发 self-heal"
        );
    }

    // 崩溃安全不变量①:self-heal 中途失败但 restore 成功 → 原 state 复位 + 0 restore_failed + 1 save_failed。
    // (per-index 注入器解锁:loop4 失败、path→backup 成功、heal→path 失败、restore 成功。)
    #[test]
    fn self_heal_restore_success_recovers_original() {
        let ws = temp_ws();
        let original = json!({"keep":"original"});
        save_runtime_state(&ws, &original).unwrap();
        let e = libc::EACCES;
        set_fault_plan(&[e, e, e, e, 0, e, 0]); // idx4=path→backup ok, idx5=heal→path fail, idx6=restore ok
        let r = save_runtime_state(&ws, &json!({"keep":"new"}));
        clear_fault();
        assert!(matches!(r, Err(StateError::SaveFailed(_))));
        assert_eq!(
            read_state(&ws),
            original,
            "restore 成功:原 state 复位到 state.json"
        );
        assert_eq!(
            count_event(&ws, "runtime.state.self_heal_restore_failed"),
            0
        );
        let failed = get_event(&ws, "runtime.state.save_failed");
        assert_eq!(failed["phase"], json!("save_runtime_state"));
        assert_eq!(failed["retries_used"], json!(3));
    }

    // 崩溃安全不变量②:self-heal 失败且 restore 也失败 → 原 state 在 .bak 里完好可恢复 + restore_failed 事件。
    #[test]
    fn self_heal_restore_failed_leaves_original_in_backup() {
        let ws = temp_ws();
        let original = json!({"keep":"original"});
        save_runtime_state(&ws, &original).unwrap();
        let e = libc::EACCES;
        set_fault_plan(&[e, e, e, e, 0, e, e]); // idx4=backup ok, idx5=heal fail, idx6=restore fail
        let r = save_runtime_state(&ws, &json!({"keep":"new"}));
        clear_fault();
        assert!(matches!(r, Err(StateError::SaveFailed(_))));
        assert_eq!(
            count_event(&ws, "runtime.state.self_heal_restore_failed"),
            1
        );
        assert_eq!(count_event(&ws, "runtime.state.save_failed"), 1);
        // state.json 已被 rename 到 backup(restore 失败),原 state 在 .bak 里完好(绝不丢失)。
        let baks = bak_files(&ws);
        assert_eq!(baks.len(), 1, "应有一个 .bak 存原 state");
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&baks[0]).unwrap()).unwrap();
        assert_eq!(v, original, "原 state 经 backup 可恢复");
    }

    // backup FileNotFound 分支:无前置 state.json → path→backup 当 NotFound 吞,heal 仍成功,无 .bak。
    #[test]
    fn self_heal_with_no_prior_state_swallows_backup_notfound() {
        let ws = temp_ws();
        let e = libc::EACCES;
        set_fault_plan(&[e, e, e, e]); // 仅 loop 失败;heal 的 path→backup(真 NotFound,未注入)+ heal→path 成功
        save_runtime_state(&ws, &json!({"fresh":true})).unwrap();
        clear_fault();
        assert_eq!(read_state(&ws), json!({"fresh":true}));
        assert_eq!(count_event(&ws, "runtime.state.self_healed"), 1);
        assert!(bak_files(&ws).is_empty(), "原 state 不存在 → 不应产生 .bak");
    }

    // non-ASCII 字节透传(ensure_ascii=False):中文/emoji 字面写入,不转 \\uXXXX。
    #[test]
    fn non_ascii_values_pass_through_literally() {
        let ws = temp_ws();
        save_runtime_state(&ws, &json!({"objective":"héllo🦀 世界","x":1})).unwrap();
        let bytes = std::fs::read_to_string(runtime_state_path(&ws)).unwrap();
        assert!(bytes.contains("héllo🦀 世界"), "非 ASCII 应字面保留");
        assert!(!bytes.contains("\\u"), "不应 ascii-escape");
    }

    // deep-equal 命中必须在**取锁之前**返回:持锁时对相同 state 再 save 应立即 Ok(不撞锁 timeout)。
    #[test]
    fn deep_equal_save_returns_before_lock() {
        let ws = temp_ws();
        let state = json!({"v":1});
        save_runtime_state(&ws, &state).unwrap(); // 填充缓存
        let _held = acquire_state_save_lock(&ws, 2.0).unwrap(); // 占锁
                                                                           // 若 deep-equal 不早返回,会去抢已被占的锁 → 2s timeout → Locked。Ok 即证早返回。
        assert!(
            save_runtime_state(&ws, &state).is_ok(),
            "deep-equal 应在取锁前返回"
        );
    }

    // 并发全流程 save(非仅 lock acquire):多线程存不同 state → 全 Ok + 最终文件合法 JSON + 无 tmp 残留。
    #[test]
    fn concurrent_full_flow_saves_serialize_without_corruption() {
        let ws = temp_ws();
        std::fs::create_dir_all(runtime_dir(&ws)).unwrap();
        let handles: Vec<_> = (0..6)
            .map(|t| {
                let w = ws.clone();
                std::thread::spawn(move || save_runtime_state(&w, &json!({ "t": t })))
            })
            .collect();
        for h in handles {
            h.join().unwrap().unwrap(); // 每个线程 save 都 Ok
        }
        let v = read_state(&ws); // 最终文件是合法 JSON(某个线程的 state)
        assert!(v["t"].is_number());
        let residue: Vec<_> = std::fs::read_dir(runtime_dir(&ws))
            .unwrap()
            .filter_map(std::result::Result::ok)
            .filter(|e| {
                let n = e.file_name().to_string_lossy().into_owned();
                n.ends_with(".tmp") || n.contains(".heal.")
            })
            .collect();
        assert!(residue.is_empty(), "无 tmp/heal 残留:{residue:?}");
    }

    // 锁串行化:持锁时第二个 acquire 在 timeout 内拿不到 → Locked。
    #[test]
    fn runtime_lock_serializes() {
        let ws = temp_ws();
        std::fs::create_dir_all(runtime_dir(&ws)).unwrap();
        let held = acquire_state_save_lock(&ws, 2.0).unwrap();
        // 另一线程在短 timeout 内尝试 → 应 Locked(flock 进程内/跨 fd 互斥)。
        let ws2 = ws.clone();
        let r = std::thread::spawn(move || acquire_state_save_lock(&ws2, 0.2))
            .join()
            .unwrap();
        assert!(
            matches!(r, Err(StateError::Locked(_))),
            "持锁时第二者应 Locked"
        );
        drop(held);
    }

    // ---- load 迁移(state.py:45/73/55)----

    #[test]
    fn normalize_agent_session_state_fills_fields_in_order() {
        let mut state = json!({"agents": {"w1": {"session_id": "keep"}}});
        normalize_agent_session_state(&mut state);
        let expected = json!({"agents": {"w1": {
            "session_id": "keep", "rollout_path": null, "captured_at": null,
            "captured_via": null, "attribution_confidence": null, "spawn_cwd": null,
        }}});
        assert_eq!(
            serde_json::to_string(&state).unwrap(),
            serde_json::to_string(&expected).unwrap()
        );
    }

    #[test]
    fn migrate_active_team_key_branches() {
        // session_name 存在 → seed = team_state_key。
        let mut m1 = json!({"session_name": "s", "team_dir": "/w/.team/tk", "teams": {}});
        assert!(migrate_active_team_key(&mut m1));
        assert_eq!(m1["active_team_key"], json!("tk"));
        // 单 team → 取唯一 key。
        let mut m2 = json!({"teams": {"only": {}}});
        assert!(migrate_active_team_key(&mut m2));
        assert_eq!(m2["active_team_key"], json!("only"));
        // 多 team 无 session → None。
        let mut m3 = json!({"teams": {"a": {}, "b": {}}});
        assert!(migrate_active_team_key(&mut m3));
        assert_eq!(m3["active_team_key"], json!(null));
        // 已有 active_team_key → 不迁移。
        let mut m4 = json!({"active_team_key": "x"});
        assert!(!migrate_active_team_key(&mut m4));
    }

    #[test]
    fn load_runtime_state_missing_returns_default() {
        let ws = temp_ws();
        let s = load_runtime_state(&ws).unwrap();
        assert_eq!(
            s,
            json!({"agents": {}, "tasks": [], "session_name": null, "active_team_key": null})
        );
    }

    #[test]
    fn load_runtime_state_migrates_and_persists() {
        // legacy state:有 session_name、无 active_team_key、agent 缺 session 字段、team_owner 缺 uuid。
        let ws = temp_ws();
        std::fs::create_dir_all(runtime_dir(&ws)).unwrap();
        let legacy = json!({
            "session_name": "sess",
            "team_dir": "/w/.team/tk",
            "agents": {"w1": {"agent_id": "w1"}},
            "team_owner": {"pane_id": "%1", "machine_fingerprint": "fp"},
        });
        std::fs::write(
            runtime_state_path(&ws),
            serde_json::to_string(&legacy).unwrap(),
        )
        .unwrap();
        let s = load_runtime_state(&ws).unwrap();
        // active_team_key seed = team_state_key = "tk"。
        assert_eq!(s["active_team_key"], json!("tk"));
        // agent session 字段补 None。
        assert_eq!(s["agents"]["w1"]["spawn_cwd"], json!(null));
        // team_owner 补 leader_session_uuid。
        assert_eq!(
            s["team_owner"]["leader_session_uuid"]
                .as_str()
                .unwrap()
                .len(),
            32
        );
        // 迁移已回写磁盘(再 load 不再变;active_team_key 已在)。
        let on_disk = read_state(&ws);
        assert_eq!(on_disk["active_team_key"], json!("tk"));
        assert_eq!(
            on_disk["team_owner"]["leader_session_uuid"],
            s["team_owner"]["leader_session_uuid"]
        );
    }

    // 对抗 P1:legacy 文件**已有 active_team_key** 但缺 leader_session_uuid。load 内存补 uuid,
    // 但 save 对 on-disk existing 同样 normalize+migrate 后发现等价 → **不重写**,磁盘字节恒等。
    // (此前 save 比 raw existing 漏了这两步 → spurious 重写成 pretty 形,破坏 load+save 字节恒等。)
    #[test]
    fn load_does_not_rewrite_already_migrated_equivalent_legacy() {
        let ws = temp_ws();
        std::fs::create_dir_all(runtime_dir(&ws)).unwrap();
        let legacy = r#"{"active_team_key": "preset", "session_name": "sess", "team_owner": {"pane_id": "%1"}}"#;
        std::fs::write(runtime_state_path(&ws), legacy).unwrap();
        let before = std::fs::read_to_string(runtime_state_path(&ws)).unwrap();
        let loaded = load_runtime_state(&ws).unwrap();
        // 内存态补了 uuid(证明确实需要迁移)。
        assert_eq!(
            loaded["team_owner"]["leader_session_uuid"]
                .as_str()
                .unwrap()
                .len(),
            32
        );
        // 但磁盘未被重写(字节恒等)。
        let after = std::fs::read_to_string(runtime_state_path(&ws)).unwrap();
        assert_eq!(
            after, before,
            "已是迁移等价形的 legacy 文件不得 spurious 重写"
        );
    }

    // Phase C: persist no longer repairs stale topology by cloning missing rows.
    // A stale non-lifecycle save that would remove a live row must surface a
    // typed conflict and leave disk unchanged.
    #[test]
    fn stale_snapshot_cannot_overwrite_new_topology() {
        let ws = temp_ws();
        let latest = json!({
            "session_name": "team-a",
            "active_team_key": "team-a",
            "agents": {
                "w1": {
                    "status": "running",
                    "provider": "codex",
                    "agent_id": "w1",
                    "window": "w1-new",
                    "pane_id": "%2",
                    "pane_pid": 222,
                    "spawned_at": "2026-06-01T00:00:00Z",
                    "spawn_epoch": 2
                }
            },
        });
        write_state(&ws, &latest);
        let incoming = json!({
            "session_name": "team-a",
            "active_team_key": "team-a",
            "agents": {
                "w1": {
                    "status": "running",
                    "provider": "codex",
                    "agent_id": "w1",
                    "window": "w1-old",
                    "pane_id": "%1",
                    "pane_pid": 111,
                    "spawned_at": "2026-05-31T00:00:00Z",
                    "spawn_epoch": 1
                }
            },
        });
        let err = save_runtime_state(&ws, &incoming).expect_err("stale topology must conflict");
        assert!(matches!(err, StateError::SaveConflict(_)));
        let message = err.to_string();
        assert!(message.contains("agent_id=w1"), "message={message}");
        assert!(message.contains("projection=agents"), "message={message}");
        assert!(message.contains("pane_id"), "message={message}");
        assert_eq!(
            read_state(&ws),
            latest,
            "conflict must leave disk unchanged"
        );
    }

    fn drifted_root_projection() -> Value {
        let current = json!({
            "agent_id": "worker", "status": "running", "pane_id": "%20",
            "pane_pid": 200, "window": "worker", "spawned_at": "new", "spawn_epoch": 2,
            "session_id": "current-session", "rollout_path": "/current/session"
        });
        let obsolete = json!({
            "agent_id": "frontend-dev", "status": "running", "pane_id": "%1",
            "pane_pid": 100, "window": "frontend-dev", "spawned_at": "old", "spawn_epoch": 1
        });
        let mut state = json!({
            "active_team_key": "alpha", "team_key": "alpha", "session_name": "team-alpha",
            "agents": {"frontend-dev": obsolete.clone(), "worker": obsolete.clone()},
            "agent_lifecycle": {"worker": {"state": "retired"}},
            "teams": {
                "alpha": {
                    "team_key": "alpha", "session_name": "team-alpha",
                    "agents": {"worker": current},
                    "agent_lifecycle": {"frontend-dev": {"state": "retired", "reason": "remove-agent"}},
                    "team_owner": {"leader_session_uuid": "owner-alpha", "owner_epoch": 1},
                    "leader_receiver": {"leader_session_uuid": "owner-alpha", "owner_epoch": 1}
                },
                "beta": {"team_key": "beta", "session_name": "team-beta", "agents": {"frontend-dev": obsolete}}
            }
        });
        normalize_agent_session_state(&mut state);
        state
    }

    #[test]
    fn canonical_projection_repairs_drifted_root_during_receiver_cas() {
        let ws = temp_ws();
        let latest = drifted_root_projection();
        write_state(&ws, &latest);
        let mut incoming = crate::state::projection::project_top_level_view(&latest, "alpha");
        incoming["teams"]["alpha"]["team_owner"]["owner_epoch"] = json!(2);
        incoming["teams"]["alpha"]["leader_receiver"]["owner_epoch"] = json!(2);
        save_runtime_state_with_receiver_authority_and_expected(
            &ws, &incoming, "alpha", &latest["teams"]["alpha"]["team_owner"],
            &latest["teams"]["alpha"]["leader_receiver"],
        ).unwrap();
        let saved = read_state(&ws);
        assert_eq!(saved["agents"], latest["teams"]["alpha"]["agents"]);
        assert_eq!(saved["agents"], saved["teams"]["alpha"]["agents"]);
        assert_eq!(saved["agent_lifecycle"], latest["teams"]["alpha"]["agent_lifecycle"]);
        assert_eq!(saved["teams"]["beta"], latest["teams"]["beta"]);
        assert_eq!(saved["teams"]["alpha"]["team_owner"]["owner_epoch"], json!(2));
        assert_eq!(saved["teams"]["alpha"]["leader_receiver"]["owner_epoch"], json!(2));
    }

    #[test]
    fn canonical_projection_empty_roster_does_not_resurrect_root_rows() {
        let ws = temp_ws();
        let mut latest = drifted_root_projection();
        latest["teams"]["alpha"]["agents"] = json!({});
        write_state(&ws, &latest);
        let incoming = crate::state::projection::project_top_level_view(&latest, "alpha");
        save_runtime_state(&ws, &incoming).unwrap();
        let saved = read_state(&ws);
        assert_eq!(saved["agents"], json!({}));
        assert_eq!(saved["teams"]["beta"], latest["teams"]["beta"]);
    }

    #[test]
    fn canonical_projection_preserves_live_roster_conflicts() {
        for omit in [false, true] {
            let ws = temp_ws();
            let latest = drifted_root_projection();
            write_state(&ws, &latest);
            let before = std::fs::read(runtime_state_path(&ws)).unwrap();
            let mut incoming = crate::state::projection::project_top_level_view(&latest, "alpha");
            if omit {
                incoming["teams"]["alpha"]["agents"] = json!({});
            } else {
                incoming["teams"]["alpha"]["agents"]["worker"]["pane_id"] = json!("%stale");
            }
            incoming["agents"] = incoming["teams"]["alpha"]["agents"].clone();
            let err = save_runtime_state(&ws, &incoming).unwrap_err();
            assert!(matches!(err, StateError::SaveConflict(_)));
            assert!(err.to_string().contains("agent_id=worker"));
            assert_eq!(std::fs::read(runtime_state_path(&ws)).unwrap(), before);
        }
    }

    #[test]
    fn canonical_projection_preserves_owner_receiver_cas() {
        let ws = temp_ws();
        let latest = drifted_root_projection();
        write_state(&ws, &latest);
        let before = std::fs::read(runtime_state_path(&ws)).unwrap();
        let incoming = crate::state::projection::project_top_level_view(&latest, "alpha");
        let err = save_runtime_state_with_receiver_authority_and_expected(
            &ws, &incoming, "alpha", &json!({"owner_epoch": 0}),
            &latest["teams"]["alpha"]["leader_receiver"],
        ).unwrap_err();
        assert!(matches!(err, StateError::SaveConflict(_)));
        assert!(err.to_string().contains("owner/receiver changed before commit"));
        assert_eq!(std::fs::read(runtime_state_path(&ws)).unwrap(), before);
    }

    #[test]
    fn nonprojected_and_legacy_writers_keep_root_topology_guard() {
        for canonical in [false, true] {
            let ws = temp_ws();
            let mut latest = drifted_root_projection();
            if !canonical {
                latest.as_object_mut().unwrap().remove("teams");
            }
            write_state(&ws, &latest);
            let before = std::fs::read(runtime_state_path(&ws)).unwrap();
            let mut incoming = latest.clone();
            incoming["agents"].as_object_mut().unwrap().remove("frontend-dev");
            let err = save_runtime_state(&ws, &incoming).unwrap_err();
            assert!(matches!(err, StateError::SaveConflict(_)));
            assert!(err.to_string().contains("agent_id=frontend-dev"));
            assert_eq!(std::fs::read(runtime_state_path(&ws)).unwrap(), before);
        }
    }

    #[test]
    fn vacant_roster_preserve_cannot_resurrect_live_topology() {
        let ws = temp_ws();
        let latest = json!({
            "session_name": "team-a",
            "active_team_key": "team-a",
            "agents": {
                "w1": {"status": "running", "provider": "codex", "agent_id": "w1"},
                "joiner": {
                    "status": "running",
                    "provider": "codex",
                    "agent_id": "joiner",
                    "window": "joiner",
                    "pane_id": "%9",
                    "spawned_at": "2026-06-01T00:00:00Z",
                    "spawn_epoch": 1
                }
            },
        });
        write_state(&ws, &latest);
        let incoming = json!({
            "session_name": "team-a",
            "active_team_key": "team-a",
            "agents": { "w1": {"status": "running", "provider": "codex", "agent_id": "w1"} },
        });
        let err = save_runtime_state(&ws, &incoming).expect_err("missing live row must conflict");
        assert!(matches!(err, StateError::SaveConflict(_)));
        assert!(err.to_string().contains("agent_id=joiner"));
    }

    #[test]
    fn vacant_non_live_roster_preserve_is_allow_list_only() {
        let ws = temp_ws();
        write_state(
            &ws,
            &json!({
                "session_name": "team-a",
                "active_team_key": "team-a",
                "agents": {
                    "typed": {
                        "agent_id": "typed",
                        "provider": "codex",
                        "role": "Developer",
                        "model": "gpt-5.5",
                        "status": "running",
                        "spawn_cwd": "/tmp/old",
                        "session_id": "old-session",
                        "rollout_path": "/tmp/old.jsonl"
                    }
                },
            }),
        );
        let incoming = json!({
            "session_name": "team-a",
            "active_team_key": "team-a",
            "agents": {},
        });
        save_runtime_state(&ws, &incoming).unwrap();
        let saved = read_state(&ws);
        let typed = saved.pointer("/agents/typed").expect("typed stub");
        assert_eq!(typed.get("provider").and_then(Value::as_str), Some("codex"));
        assert_eq!(typed.get("role").and_then(Value::as_str), Some("Developer"));
        assert_eq!(typed.get("model").and_then(Value::as_str), Some("gpt-5.5"));
        for forbidden in ["status", "spawn_cwd", "session_id", "rollout_path"] {
            assert!(
                typed.get(forbidden).is_none(),
                "typed roster stub must not copy {forbidden}; typed={typed}"
            );
        }
    }


    #[test]
    fn deleted_ids_stay_dead_even_when_latest_has_live_topology() {
        let ws = temp_ws();
        write_state(
            &ws,
            &json!({
                "session_name": "team-a",
                "active_team_key": "team-a",
                "agents": {
                    "gone": {
                        "status": "running",
                        "provider": "codex",
                        "agent_id": "gone",
                        "window": "gone",
                        "pane_id": "%7",
                        "spawn_epoch": 1
                    },
                },
            }),
        );
        let incoming = json!({
            "session_name": "team-a",
            "active_team_key": "team-a",
            "agents": {},
        });
        save_runtime_state_with_deleted_agents(&ws, &incoming, &["gone"]).unwrap();
        let saved = read_state(&ws);
        assert!(
            saved.pointer("/agents/gone").is_none(),
            "deleted_agent_ids 豁免:被 remove 的 `gone` 不得被 preserve 复活;saved={saved}"
        );
    }

    #[test]
    fn stopped_intent_and_resume_metadata_survive_stale_writers_until_targeted_start() {
        let ws = temp_ws();
        let held = json!({"agent_id":"held","provider":"codex","status":"stopped","explicit_stop":true,
            "session_id":"same-session","rollout_path":"/controlled/rollout","captured_at":"2026-10-12T00:00:00Z",
            "captured_via":"native","generation":7});
        let mut latest = json!({"session_name":"team-a","active_team_key":"team-a","agents":{"held":held},
            "teams":{"team-a":{"session_name":"team-a","agents":{"held":held}}}});
        normalize_agent_session_state(&mut latest);
        for omit in [false, true] {
            write_state(&ws, &latest);
            let before = read_state(&ws);
            let held_root = before.pointer("/agents/held").unwrap().clone();
            let held_team = before.pointer("/teams/team-a/agents/held").unwrap().clone();
            let rows = if omit { json!({}) } else { json!({"held":{"agent_id":"held","provider":"codex","status":"running","explicit_stop":false,"session_id":"stale"}}) };
            let stale = json!({"session_name":"team-a","active_team_key":"team-a","agents":rows,
                "teams":{"team-a":{"session_name":"team-a","agents":rows}},"delivery":{"message":"observed"}});
            save_runtime_state(&ws, &stale).unwrap();
            let saved = read_state(&ws);
            assert_eq!(saved.pointer("/agents/held"), Some(&held_root));
            assert_eq!(saved.pointer("/teams/team-a/agents/held"), Some(&held_team));
            assert_eq!(saved.pointer("/delivery/message"), Some(&json!("observed")));
        }
        let mut started = latest;
        for pointer in ["/agents/held", "/teams/team-a/agents/held"] {
            let row = started.pointer_mut(pointer).unwrap();
            row["status"] = json!("running");
            row["explicit_stop"] = json!(false);
        }
        save_runtime_state_with_lifecycle_topology_authority(&ws, &started, "team-a", &["held"]).unwrap();
        let saved = read_state(&ws);
        assert_eq!(saved.pointer("/agents/held/explicit_stop"), Some(&json!(false)));
        assert_eq!(saved.pointer("/agents/held/session_id"), Some(&json!("same-session")));
        assert_eq!(saved.pointer("/teams/team-a/agents/held/explicit_stop"), Some(&json!(false)));
    }

    #[test]
    fn lifecycle_topology_authority_only_applies_to_target_agent() {
        let ws = temp_ws();
        let latest = json!({
            "session_name": "team-a",
            "active_team_key": "team-a",
            "agents": {
                "target": {"agent_id": "target", "provider": "codex", "window": "target", "pane_id": "%1", "spawn_epoch": 1},
                "other": {"agent_id": "other", "provider": "codex", "window": "other", "pane_id": "%2", "spawn_epoch": 1}
            },
        });
        write_state(&ws, &latest);
        let incoming = json!({
            "session_name": "team-a",
            "active_team_key": "team-a",
            "agents": {
                "target": {"agent_id": "target", "provider": "codex", "status": "stopped"},
                "other": {"agent_id": "other", "provider": "codex", "window": "old-other", "pane_id": "%old", "spawn_epoch": 1}
            },
        });
        // Entity-scoped writers (M5, D-M5-8): the ordinary writer still refuses the stale
        // peer view, but a writer bounded to `target` never writes `other`, so its stale copy
        // of `other` is ignored instead of conflicting, and the newer row on disk survives.
        let before = read_state(&ws);
        assert!(matches!(save_runtime_state(&ws, &incoming), Err(StateError::SaveConflict(_))));
        assert_eq!(read_state(&ws), before);
        save_runtime_state_with_lifecycle_topology_authority(&ws, &incoming, "team-a", &["target"])
            .unwrap();
        let saved = read_state(&ws);
        for field in ["window", "pane_id", "spawn_epoch"] {
            assert_eq!(saved["agents"]["other"][field], before["agents"]["other"][field], "{field}");
        }
        assert_eq!(saved["agents"]["target"]["status"], json!("stopped"));
    }

    #[test]
    fn lifecycle_topology_authority_can_clear_target_topology() {
        let ws = temp_ws();
        write_state(
            &ws,
            &json!({
                "session_name": "team-a",
                "active_team_key": "team-a",
                "agents": {
                    "target": {"agent_id": "target", "provider": "codex", "window": "target", "pane_id": "%1", "spawn_epoch": 1}
                },
            }),
        );
        let incoming = json!({
            "session_name": "team-a",
            "active_team_key": "team-a",
            "agents": {
                "target": {"agent_id": "target", "provider": "codex", "status": "stopped"}
            },
        });
        save_runtime_state_with_lifecycle_topology_authority(&ws, &incoming, "team-a", &["target"])
            .unwrap();
        let target = read_state(&ws).pointer("/agents/target").cloned().unwrap();
        assert!(
            target.get("pane_id").is_none(),
            "target topology was intentionally cleared: {target}"
        );
        assert!(
            target.get("window").is_none(),
            "target window was intentionally cleared: {target}"
        );
    }

    #[test]
    fn lifecycle_authority_preserves_stale_omitted_finalized_peer() {
        let latest_state = || {
            json!({
                "session_name": "team-a",
                "active_team_key": "team-a",
                "agents": {
                    "f1": {
                        "agent_id": "f1",
                        "provider": "codex",
                        "role": "Developer",
                        "model": "gpt-5.5",
                        "status": "running",
                        "session_id": "session-f1",
                        "rollout_path": "/tmp/f1.jsonl",
                        "captured_at": "2026-08-28T00:00:00Z",
                        "captured_via": "contract-fixture",
                        "attribution_confidence": "high",
                        "capture_state": "complete",
                        "spawn_cwd": "/tmp/f1",
                        "owner_team_id": "team-a",
                        "pane_id": "%1",
                        "pane_pid": 101,
                        "window": "f1",
                        "spawned_at": "2026-08-28T00:00:01Z",
                        "spawn_epoch": 1
                    }
                }
            })
        };
        let f2 = json!({
            "agent_id": "f2",
            "provider": "codex",
            "role": "Developer",
            "model": "gpt-5.5",
            "status": "running",
            "session_id": "session-f2",
            "rollout_path": "/tmp/f2.jsonl",
            "captured_at": "2026-08-28T00:00:02Z",
            "captured_via": "contract-fixture",
            "attribution_confidence": "high",
            "capture_state": "complete",
            "spawn_cwd": "/tmp/f2",
            "owner_team_id": "team-a",
            "pane_id": "%2",
            "pane_pid": 102,
            "window": "f2",
            "spawned_at": "2026-08-28T00:00:03Z",
            "spawn_epoch": 1
        });

        // A stale f2 finalization omitted the peer that finalized after its
        // snapshot. Lifecycle authority preserves f1 byte-for-byte and writes f2.
        let ws = temp_ws();
        let latest = latest_state();
        write_state(&ws, &latest);
        let incoming = json!({
            "session_name": "team-a",
            "active_team_key": "team-a",
            "agents": {"f2": f2.clone()}
        });
        save_runtime_state_with_lifecycle_topology_authority(&ws, &incoming, "team-a", &["f2"])
            .unwrap();
        let saved = read_state(&ws);
        assert_eq!(saved["agents"]["f1"], latest["agents"]["f1"]);
        assert_eq!(saved["agents"]["f2"], f2);

        // Captured R4 f1/f2 shape: the writer includes a stale, already
        // running f1 snapshot while finalizing f2. Lifecycle authority must
        // preserve f1 byte-for-byte rather than report SaveConflict for its
        // five topology fields.
        let ws = temp_ws();
        let latest = latest_state();
        write_state(&ws, &latest);
        let incoming = json!({
            "session_name": "team-a",
            "active_team_key": "team-a",
            "agents": {
                "f1": {
                    "agent_id": "f1",
                    "provider": "codex",
                    "status": "running",
                    "session_id": "session-f1",
                    "rollout_path": "/tmp/f1.jsonl",
                    "captured_at": "2026-08-28T00:00:00Z",
                    "captured_via": "contract-fixture",
                    "attribution_confidence": "high",
                    "capture_state": "complete",
                    "spawn_cwd": "/tmp/f1",
                    "owner_team_id": "team-a",
                    "pane_id": "%stale",
                    "pane_pid": 999,
                    "window": "f1-stale",
                    "spawned_at": "2026-08-27T23:59:59Z",
                    "spawn_epoch": 0
                },
                "f2": f2.clone()
            }
        });
        save_runtime_state_with_lifecycle_topology_authority(&ws, &incoming, "team-a", &["f2"])
            .unwrap();
        let saved = read_state(&ws);
        assert_eq!(saved["agents"]["f1"], latest["agents"]["f1"]);
        assert_eq!(saved["agents"]["f2"], f2);

        // The same omission without lifecycle authority remains a conflict.
        let ws = temp_ws();
        let latest = latest_state();
        write_state(&ws, &latest);
        let incoming = json!({
            "session_name": "team-a",
            "active_team_key": "team-a",
            "agents": {"f2": f2.clone()}
        });
        assert!(matches!(
            save_runtime_state(&ws, &incoming),
            Err(StateError::SaveConflict(_))
        ));
        assert_eq!(read_state(&ws), latest);

        // Explicit deletion remains authoritative and must not be resurrected.
        let ws = temp_ws();
        let latest = latest_state();
        write_state(&ws, &latest);
        let incoming = json!({
            "session_name": "team-a",
            "active_team_key": "team-a",
            "agents": {"f2": f2}
        });
        save_runtime_state_with_deleted_agents(&ws, &incoming, &["f1"]).unwrap();
        let saved = read_state(&ws);
        assert!(saved["agents"].get("f1").is_none());
        assert!(saved["agents"].get("f2").is_some());
    }

    #[test]
    fn lifecycle_authority_preserves_peer_that_started_after_roster_stub_snapshot() {
        let ws = temp_ws();
        write_state(
            &ws,
            &json!({
                "session_name": "team-a",
                "active_team_key": "team-a",
                "agents": {"f1": {"provider": "claude", "status": "starting"}}
            }),
        );
        // f2 loaded before f1's reservation. Persist carries the still-unspawned
        // f1 forward as an actual roster stub, not a fabricated test shape.
        let incoming = json!({
            "session_name": "team-a",
            "active_team_key": "team-a",
            "agents": {"f2": {"provider": "claude", "status": "starting"}}
        });
        save_runtime_state_with_lifecycle_topology_authority(&ws, &incoming, "team-a", &["f2"])
            .unwrap();
        let mut stale = read_state(&ws);
        // M5 (D-M5-8): the undeclared peer's pending reservation is kept verbatim rather than
        // stripped to a roster stub.
        assert_eq!(stale["agents"]["f1"]["status"], json!("starting"));
        assert!(live_topology_fields(&stale["agents"]["f1"]).is_empty());

        // f1 starts after f2 takes its snapshot; capture is not complete yet.
        let mut started = stale.clone();
        started["agents"]["f1"] = json!({
            "provider": "claude",
            "status": "running",
            "pane_id": "%1",
            "pane_pid": 101,
            "window": "f1",
            "spawned_at": "2026-10-11T05:55:20Z",
            "spawn_epoch": 1,
            "_pending_session_id": "session-f1"
        });
        normalize_agent_session_state(&mut started);
        save_runtime_state_with_lifecycle_topology_authority(&ws, &started, "team-a", &["f1"])
            .unwrap();
        let latest = read_state(&ws);
        stale["agents"]["f2"] = json!({
            "provider": "claude",
            "status": "running",
            "pane_id": "%2",
            "pane_pid": 102,
            "window": "f2",
            "spawned_at": "2026-10-11T05:55:21Z",
            "spawn_epoch": 1,
            "_pending_session_id": "session-f2"
        });

        // Ordinary writers still cannot overwrite the live peer from a stale snapshot. Now that
        // the snapshot carries f1's reservation rather than a stub, the writer may conflict or
        // merge, but f1's newer capture must survive either way.
        match save_runtime_state(&ws, &stale) {
            Ok(()) | Err(StateError::SaveConflict(_)) => {}
            other => panic!("unexpected ordinary save outcome: {other:?}"),
        }
        assert_eq!(read_state(&ws)["agents"]["f1"], latest["agents"]["f1"]);
        save_runtime_state_with_lifecycle_topology_authority(&ws, &stale, "team-a", &["f2"])
            .unwrap();
        let saved = read_state(&ws);
        assert_eq!(saved["agents"]["f1"], latest["agents"]["f1"]);
        assert_eq!(saved["agents"]["f2"], stale["agents"]["f2"]);
    }

    #[test]
    fn lifecycle_authority_preserves_complete_latest_row_for_starting_peer() {
        let ws = temp_ws();
        let latest = json!({
            "session_name": "team-a",
            "active_team_key": "team-a",
            "agents": {
                "f1": {
                    "agent_id": "f1",
                    "provider": "codex",
                    "status": "running",
                    "session_id": "session-f1",
                    "rollout_path": "/tmp/f1.jsonl",
                    "captured_at": "2026-08-28T00:00:00Z",
                    "captured_via": "contract-fixture",
                    "attribution_confidence": "high",
                    "capture_state": "complete",
                    "spawn_cwd": "/tmp/f1",
                    "owner_team_id": "team-a",
                    "pane_id": "%1",
                    "pane_pid": 101,
                    "window": "f1",
                    "spawned_at": "2026-08-28T00:00:01Z",
                    "spawn_epoch": 1
                }
            }
        });
        write_state(&ws, &latest);
        let incoming = json!({
            "session_name": "team-a",
            "active_team_key": "team-a",
            "agents": {
                "f1": {
                    "agent_id": "f1",
                    "provider": "codex",
                    "status": "starting",
                    "stale_metadata": "must-not-survive"
                },
                "f2": {"agent_id": "f2", "status": "starting"}
            }
        });
        save_runtime_state_with_lifecycle_topology_authority(&ws, &incoming, "team-a", &["f2"])
            .unwrap();
        assert_eq!(read_state(&ws)["agents"]["f1"], latest["agents"]["f1"]);
    }

    #[test]
    fn lifecycle_authority_still_conflicts_on_different_completed_topology() {
        let ws = temp_ws();
        let latest = json!({
            "session_name": "team-a",
            "active_team_key": "team-a",
            "agents": {
                "f1": {
                    "agent_id": "f1",
                    "status": "running",
                    "pane_id": "%1",
                    "pane_pid": 101,
                    "window": "f1",
                    "spawned_at": "2026-08-28T00:00:01Z",
                    "spawn_epoch": 1
                }
            }
        });
        write_state(&ws, &latest);
        let incoming = json!({
            "session_name": "team-a",
            "active_team_key": "team-a",
            "agents": {
                "f1": {
                    "agent_id": "f1",
                    "status": "running",
                    "pane_id": "%9",
                    "pane_pid": 109,
                    "window": "f1-new",
                    "spawned_at": "2026-08-28T00:00:09Z",
                    "spawn_epoch": 9
                },
                "f2": {"agent_id": "f2", "status": "running"}
            }
        });
        let err = save_runtime_state(&ws, &incoming)
            .expect_err("two completed topologies for f1 must conflict");
        assert!(matches!(err, StateError::SaveConflict(_)));
        assert!(err.to_string().contains("agent_id=f1"));
        // M5 (D-M5-8): a writer bounded to f2 does not write f1, so it neither conflicts on
        // nor replaces f1's completed topology.
        let before = read_state(&ws);
        save_runtime_state_with_lifecycle_topology_authority(&ws, &incoming, "team-a", &["f2"])
            .unwrap();
        let saved = read_state(&ws);
        for field in [
            "status",
            "pane_id",
            "pane_pid",
            "window",
            "spawned_at",
            "spawn_epoch",
        ] {
            assert_eq!(
                saved["agents"]["f1"][field], before["agents"]["f1"][field],
                "{field}"
            );
        }
        assert_eq!(saved["agents"]["f2"]["status"], json!("running"));
    }

    #[test]
    fn owner_epoch_preserve_is_explicit_and_bounded_to_team_entry() {
        let ws = temp_ws();
        write_state(
            &ws,
            &json!({
                "session_name": "team-a",
                "active_team_key": "team-a",
                "teams": {
                    "team-a": {
                        "agents": {},
                        "team_owner": {"pane_id": "%7", "owner_epoch": 7},
                        "leader_receiver": {"pane_id": "%7", "owner_epoch": 7},
                        "owner_epoch": 7
                    }
                }
            }),
        );
        let incoming = json!({
            "session_name": "team-a",
            "active_team_key": "team-a",
            "teams": {
                "team-a": {
                    "agents": {},
                    "team_owner": {"pane_id": "%3", "owner_epoch": 3},
                    "leader_receiver": {"pane_id": "%3", "owner_epoch": 3},
                    "owner_epoch": 3
                }
            }
        });
        save_runtime_state(&ws, &incoming).unwrap();
        let saved = read_state(&ws);
        assert_eq!(
            saved
                .pointer("/teams/team-a/owner_epoch")
                .and_then(Value::as_u64),
            Some(7)
        );
        assert_eq!(
            saved
                .pointer("/teams/team-a/team_owner/pane_id")
                .and_then(Value::as_str),
            Some("%7")
        );
        assert!(
            saved.get("team_owner").is_none(),
            "top-level owner must not be recreated: {saved}"
        );
        assert!(
            saved.get("owner_epoch").is_none(),
            "top-level owner_epoch must not be recreated: {saved}"
        );
    }

    // 0.5.x Windows portability Batch 7 F6 (leader msg_700a016675d0):
    // `state.transport.shim` must survive a downstream save whose
    // `incoming` was constructed from a stale in-memory Value.
    #[test]
    fn transport_shim_block_is_preserved_across_merge() {
        let ws = temp_ws();
        // Disk state has the shim block (coordinator wrote it after
        // Hello succeeded).
        write_state(
            &ws,
            &json!({
                "session_name": "team-a",
                "active_team_key": "team-a",
                "agents": {},
                "transport": {
                    "kind": "conpty",
                    "shim": { "pid": 4242, "pipe_name": r"\\.\pipe\team-agent-conpty-abc-team-a", "pipe_ready": true }
                }
            }),
        );
        // Incoming save (leader-persist or worker-persist) doesn't
        // know about the shim block.
        let incoming = json!({
            "session_name": "team-a",
            "active_team_key": "team-a",
            "agents": {},
            "transport": {
                "kind": "conpty"
            }
        });
        save_runtime_state(&ws, &incoming).unwrap();
        let saved = read_state(&ws);
        // Shim block must survive the merge.
        assert_eq!(
            saved.pointer("/transport/shim/pid").and_then(Value::as_u64),
            Some(4242),
            "shim.pid must be preserved: {saved}"
        );
        assert_eq!(
            saved
                .pointer("/transport/shim/pipe_name")
                .and_then(Value::as_str),
            Some(r"\\.\pipe\team-agent-conpty-abc-team-a"),
        );
        assert_eq!(
            saved
                .pointer("/transport/shim/pipe_ready")
                .and_then(Value::as_bool),
            Some(true),
        );
        // And the incoming's `transport.kind` still wins.
        assert_eq!(
            saved.pointer("/transport/kind").and_then(Value::as_str),
            Some("conpty"),
        );
    }

    #[test]
    fn transport_shim_incoming_authoritative_overrides_latest() {
        // If the caller has a NEWER shim block (e.g. rotation), it
        // wins — preserve_transport_shim only fills in the gap.
        let ws = temp_ws();
        write_state(
            &ws,
            &json!({
                "session_name": "team-a",
                "active_team_key": "team-a",
                "agents": {},
                "transport": {
                    "kind": "conpty",
                    "shim": { "pid": 1000, "pipe_name": "old", "pipe_ready": true }
                }
            }),
        );
        let incoming = json!({
            "session_name": "team-a",
            "active_team_key": "team-a",
            "agents": {},
            "transport": {
                "kind": "conpty",
                "shim": { "pid": 9999, "pipe_name": "new", "pipe_ready": true }
            }
        });
        save_runtime_state(&ws, &incoming).unwrap();
        let saved = read_state(&ws);
        assert_eq!(
            saved.pointer("/transport/shim/pid").and_then(Value::as_u64),
            Some(9999),
            "incoming shim block must win when both sides have one"
        );
        assert_eq!(
            saved
                .pointer("/transport/shim/pipe_name")
                .and_then(Value::as_str),
            Some("new"),
        );
    }

    #[test]
    fn transport_shim_no_leak_when_latest_lacks_block() {
        // If disk has no shim block, save must not synthesize one.
        let ws = temp_ws();
        write_state(
            &ws,
            &json!({
                "session_name": "team-a",
                "active_team_key": "team-a",
                "agents": {},
                "transport": {"kind": "tmux"}
            }),
        );
        let incoming = json!({
            "session_name": "team-a",
            "active_team_key": "team-a",
            "agents": {},
            "transport": {"kind": "tmux"}
        });
        save_runtime_state(&ws, &incoming).unwrap();
        let saved = read_state(&ws);
        assert!(
            saved.pointer("/transport/shim").is_none(),
            "shim must not appear when neither side had one: {saved}"
        );
    }

    #[test]
    fn projection_paths_do_not_cross_backfill_topology() {
        let ws = temp_ws();
        write_state(
            &ws,
            &json!({
                "session_name": "team-a",
                "active_team_key": "team-a",
                "agents": {
                    "top-only": {"agent_id": "top-only", "provider": "codex", "window": "top-only", "pane_id": "%1", "spawn_epoch": 1}
                },
                "teams": {
                    "team-a": {
                        "agents": {
                            "team-only": {"agent_id": "team-only", "provider": "codex", "window": "team-only", "pane_id": "%2", "spawn_epoch": 1}
                        }
                    }
                }
            }),
        );
        let incoming = json!({
            "session_name": "team-a",
            "active_team_key": "team-a",
            "agents": {
                "top-only": {"agent_id": "top-only", "provider": "codex", "window": "top-only", "pane_id": "%1", "spawn_epoch": 1}
            },
            "teams": {
                "team-a": {
                    "agents": {
                        "team-only": {"agent_id": "team-only", "provider": "codex", "window": "team-only", "pane_id": "%2", "spawn_epoch": 1}
                    }
                }
            }
        });
        save_runtime_state(&ws, &incoming).unwrap();
        let saved = read_state(&ws);
        assert!(
            saved.pointer("/agents/team-only").is_none(),
            "teams.<key> topology must not cross-fill top-level agents; saved={saved}"
        );
        assert!(
            saved.pointer("/teams/team-a/agents/top-only").is_none(),
            "top-level topology must not cross-fill teams.<key>.agents; saved={saved}"
        );
    }

    /// RM-039-STAT-001 second-round regression (architect verdict
    /// 2026-06-22): `migrate_team_key_to_match_active_team` must
    /// promote `team_key = active_team_key` when root `team_key` is
    /// missing AND `teams[active_team_key]` exists, and mirror it into
    /// the team-scoped slot. Coordinator tick then writes to the same
    /// teams entry that status selector reads.
    #[test]
    fn migrate_team_key_to_match_active_team_promotes_when_missing() {
        let mut state = json!({
            "active_team_key": "rm039-status-working-891",
            "session_name": "team-rm039-status-working",
            "team_dir": "./.team/current",
            "teams": {
                "rm039-status-working-891": {
                    "active_team_key": "rm039-status-working-891",
                    "session_name": "team-rm039-status-working",
                    "agents": {}
                }
            }
        });
        let changed = migrate_team_key_to_match_active_team(&mut state);
        assert!(changed, "state must be mutated when team_key is missing");
        assert_eq!(
            state.get("team_key").and_then(Value::as_str),
            Some("rm039-status-working-891"),
            "root team_key must equal active_team_key after migration"
        );
        // mirrored into the team-scoped entry
        assert_eq!(
            state
                .pointer("/teams/rm039-status-working-891/team_key")
                .and_then(Value::as_str),
            Some("rm039-status-working-891"),
            "teams[active].team_key must be set as part of the migration"
        );
        // team_state_key cascade now agrees with active_team_key.
        assert_eq!(
            crate::state::projection::team_state_key(&state),
            "rm039-status-working-891",
            "team_state_key first branch must hit `state.team_key` and \
             return the canonical key"
        );
    }

    /// Conflict cases stay observable: if `team_key` already exists,
    /// the migrator does NOT silently overwrite it, even when it
    /// disagrees with `active_team_key`. The user/team can resolve.
    #[test]
    fn migrate_team_key_to_match_active_team_is_noop_when_team_key_present() {
        let mut state = json!({
            "team_key": "explicit-key",
            "active_team_key": "different-active",
            "teams": {
                "different-active": {"agents": {}},
                "explicit-key": {"agents": {}}
            }
        });
        let changed = migrate_team_key_to_match_active_team(&mut state);
        assert!(!changed, "existing team_key must NOT be overwritten");
        assert_eq!(
            state.get("team_key").and_then(Value::as_str),
            Some("explicit-key")
        );
    }

    /// Narrow: only promote when teams[active_team_key] actually exists.
    /// Otherwise we'd be claiming a key for a non-existent team slot.
    #[test]
    fn migrate_team_key_to_match_active_team_is_noop_when_active_team_entry_missing() {
        let mut state = json!({
            "active_team_key": "missing-team",
            "teams": {
                "other": {"agents": {}}
            }
        });
        let changed = migrate_team_key_to_match_active_team(&mut state);
        assert!(
            !changed,
            "no migration when teams[active_team_key] does not exist"
        );
        assert!(state.get("team_key").is_none());
    }

    /// Null / empty active_team_key is not actionable.
    #[test]
    fn migrate_team_key_to_match_active_team_is_noop_when_active_team_key_absent() {
        for active in [json!(null), json!(""), json!(serde_json::Value::Null)] {
            let mut state = json!({
                "active_team_key": active,
                "teams": {}
            });
            assert!(
                !migrate_team_key_to_match_active_team(&mut state),
                "no migration when active_team_key is null/empty"
            );
        }
    }

    /// RM-039-STAT-001 second-round end-to-end at the persistence layer
    /// (architect verdict 2026-06-22): loading a state file in the dirty
    /// shape (active_team_key disagrees with team_dir basename, root
    /// team_key absent) must persist the canonical `team_key` so the
    /// next `save_team_scoped_state` writes the team-scoped slot at
    /// `teams[active_team_key]`, not at `teams[team_dir_basename]`.
    /// This is the bridging contract that decides whether coordinator
    /// tick's activity write lands where the status selector later reads.
    #[test]
    fn load_runtime_state_pins_team_key_from_active_team_key_on_dirty_shape() {
        let ws = temp_ws();
        let active = "rm039-status-working-891";
        let raw = json!({
            "session_name": "team-rm039-status-working",
            "team_dir": "./.team/current",
            "active_team_key": active,
            // intentionally NO root "team_key" — the dirty shape.
            "agents": {
                "coder": {"status": "running", "first_send_at": "2026-01-01T00:00:00Z"}
            },
            "teams": {
                "current": {
                    "active_team_key": active,
                    "agents": {"coder": {"status": "running"}}
                },
                active: {
                    "active_team_key": active,
                    "agents": {"coder": {"status": "running"}}
                }
            }
        });
        let runtime_dir = ws.join(".team").join("runtime");
        std::fs::create_dir_all(&runtime_dir).unwrap();
        std::fs::write(
            runtime_dir.join("state.json"),
            serde_json::to_vec_pretty(&raw).unwrap(),
        )
        .unwrap();
        // temp_ws() returns a unique path per call, so the cache
        // (keyed by path) does not collide with previous tests.

        let loaded = load_runtime_state(&ws).expect("loaded state");
        assert_eq!(
            loaded.get("team_key").and_then(Value::as_str),
            Some(active),
            "load_runtime_state must promote team_key=active_team_key on the dirty shape"
        );
        // team_state_key now cascades to state.team_key, returning the
        // canonical key instead of the team_dir basename.
        assert_eq!(
            crate::state::projection::team_state_key(&loaded),
            active,
            "team_state_key must return the canonical key after migration"
        );

        // Re-read from disk (not cache) to confirm the migration was persisted.
        let on_disk: Value =
            serde_json::from_str(&std::fs::read_to_string(runtime_dir.join("state.json")).unwrap())
                .unwrap();
        assert_eq!(
            on_disk.get("team_key").and_then(Value::as_str),
            Some(active),
            "migration must be persisted to disk so subsequent processes see it"
        );
    }

    /// 0.4.6 tuple-atomic contract test #1 (audit §Required Tests, line 264):
    /// latest has `session_id` only (PARTIAL TUPLE), incoming has null
    /// tuple → no backfill. This is bug-045's core failure mode: persist
    /// must not resurrect a scalar session_id when the latest row's tuple
    /// is incomplete.
    #[test]
    fn backfill_capture_skips_when_latest_tuple_is_partial() {
        let mut incoming = json!({
            "session_id": Value::Null,
            "rollout_path": Value::Null,
            "captured_at": Value::Null,
            "captured_via": Value::Null,
        });
        let latest = json!({
            "session_id": "partial-only-uuid",
            "rollout_path": Value::Null,
            "captured_at": Value::Null,
            "captured_via": Value::Null,
        });
        backfill_capture_fields(&mut incoming, &latest);
        assert_eq!(
            incoming.get("session_id"),
            Some(&Value::Null),
            "0.4.6: partial latest tuple must NOT backfill session_id; got {incoming}"
        );
    }

    /// 0.4.6 tuple-atomic contract test #2 (audit, line 265):
    /// latest has complete tuple, incoming has null tuple → all 4 fields
    /// backfilled together. This is the concurrent-capture protection
    /// (A0/R2) that must still work after the tuple-atomic rewrite.
    #[test]
    fn backfill_capture_atomically_copies_complete_tuple() -> crate::TestResult {
        let mut incoming = json!({
            "session_id": Value::Null,
            "rollout_path": Value::Null,
            "captured_at": Value::Null,
            "captured_via": Value::Null,
        });
        let latest = json!({
            "session_id": "real-uuid",
            "rollout_path": "/tmp/real.jsonl",
            "captured_at": "2026-06-25T10:00:00+00:00",
            "captured_via": "session.captured",
            "attribution_confidence": "high",
        });
        backfill_capture_fields(&mut incoming, &latest);
        assert_eq!(
            incoming.get("session_id").and_then(Value::as_str),
            Some("real-uuid")
        );
        assert_eq!(
            incoming.get("rollout_path").and_then(Value::as_str),
            Some("/tmp/real.jsonl")
        );
        assert_eq!(
            incoming.get("captured_at").and_then(Value::as_str),
            Some("2026-06-25T10:00:00+00:00")
        );
        assert_eq!(
            incoming.get("captured_via").and_then(Value::as_str),
            Some("session.captured")
        );
        assert_eq!(
            incoming
                .get("attribution_confidence")
                .and_then(Value::as_str),
            Some("high"),
            "attribution_confidence rides with the tuple"
        );

        // A complete tuple still must not return to a deliberately cleared seat.
        let ws = temp_ws();
        let saved = json!({"active_team_key":"team-a","agents":{"worker":latest}});
        let cleared = json!({"active_team_key":"team-a","agents":{"worker":{}}});
        write_state(&ws, &saved);
        save_runtime_state(&ws, &cleared)?;
        assert_eq!(read_state(&ws)["agents"]["worker"]["session_id"], "real-uuid");
        std::fs::remove_dir_all(ws)?;
        for save in [
            save_runtime_state_with_team_tombstoned_agents,
            save_runtime_state_with_team_tombstone_lifecycle_topology_authority,
            |ws: &Path, state: &Value, team: &str, ids: &[&str]| {
                save_runtime_state_with_lifecycle_topology_authority_and_capture_backfill_skip(
                    ws, state, team, ids, ids,
                )
            },
        ] {
            let ws = temp_ws();
            write_state(&ws, &saved);
            save(&ws, &cleared, "team-a", &["worker"])?;
            let state = read_state(&ws);
            let worker = &state["agents"]["worker"];
            assert!(worker.is_object() && worker["session_id"].is_null(), "{worker}");
            std::fs::remove_dir_all(ws)?;
        }
        Ok(())
    }

    /// 0.4.6 tuple-atomic contract test #3 (audit, line 266):
    /// latest has complete tuple for one session_id, incoming has non-null
    /// DIFFERENT session_id → no mixed tuple. Prevents one writer's
    /// session_id getting glued to another writer's rollout_path/captured_at.
    #[test]
    fn backfill_capture_refuses_mixing_different_session_ids() {
        let mut incoming = json!({
            "session_id": "incoming-different-uuid",
            "rollout_path": Value::Null,
            "captured_at": Value::Null,
            "captured_via": Value::Null,
        });
        let latest = json!({
            "session_id": "latest-uuid",
            "rollout_path": "/tmp/latest.jsonl",
            "captured_at": "2026-06-25T10:00:00+00:00",
            "captured_via": "session.captured",
        });
        backfill_capture_fields(&mut incoming, &latest);
        // session_id stays as incoming (not overwritten).
        assert_eq!(
            incoming.get("session_id").and_then(Value::as_str),
            Some("incoming-different-uuid"),
            "0.4.6: incoming session_id must not be overwritten by a different latest"
        );
        // Sibling fields stay null (no cross-session mixing).
        assert_eq!(
            incoming.get("rollout_path"),
            Some(&Value::Null),
            "0.4.6: must not copy latest rollout_path onto a different session_id"
        );
    }

    /// 0.4.6 tuple-atomic contract test #4 (audit, line 267):
    /// `normalize_agent_session_state` may only insert null defaults — it
    /// must never create non-null session truth.
    #[test]
    fn normalize_agent_session_state_only_inserts_null_defaults() {
        let mut state = json!({
            "agents": {
                "alpha": {}
            }
        });
        normalize_agent_session_state(&mut state);
        let alpha = state.pointer("/agents/alpha").expect("alpha");
        for field in [
            "session_id",
            "rollout_path",
            "captured_at",
            "captured_via",
            "attribution_confidence",
            "spawn_cwd",
        ] {
            assert_eq!(
                alpha.get(field),
                Some(&Value::Null),
                "normalize must insert null for {field}; got {alpha}"
            );
        }
    }

    /// Bug 045 end-to-end persist regression: poisoned latest (session_id
    /// but no captured_at/captured_via) cannot resurrect a cleared incoming
    /// row through a real save → reload cycle.
    #[test]
    fn poisoned_partial_latest_does_not_resurrect_on_save_reload() {
        let ws = temp_ws();
        // Seed disk with the exact bug-045 poisoned shape: session_id set,
        // no captured_at / captured_via / rollout_path.
        let poisoned = json!({
            "session_name": "team-bug045-poisoned",
            "team_key": "teamP",
            "agents": {
                "alpha": {
                    "status": "stopped",
                    "provider": "claude",
                    "session_id": "stale-poisoned-uuid",
                    "rollout_path": Value::Null,
                    "captured_at": Value::Null,
                    "captured_via": Value::Null
                }
            }
        });
        save_runtime_state(&ws, &poisoned).unwrap();

        // Restart-fresh writes a cleared row.
        let cleared = json!({
            "session_name": "team-bug045-poisoned",
            "team_key": "teamP",
            "agents": {
                "alpha": {
                    "status": "running",
                    "provider": "claude",
                    "session_id": Value::Null,
                    "rollout_path": Value::Null,
                    "captured_at": Value::Null,
                    "captured_via": Value::Null
                }
            }
        });
        save_runtime_state(&ws, &cleared).unwrap();

        let on_disk = read_state(&ws);
        let alpha = on_disk.pointer("/agents/alpha").expect("alpha");
        assert_eq!(
            alpha.get("session_id"),
            Some(&Value::Null),
            "0.4.6: partial poisoned latest must not resurrect cleared session_id; got {alpha}"
        );
    }

    fn ownership_projection(session: &str, tty: &str) -> Value {
        let entry = json!({
            "session_name": "team-authority-merge",
            "owner_epoch": 10,
            "team_owner": {"status": "attached", "owner_epoch": 10, "pane_id": "%7"},
            "leader_receiver": {
                "status": "attached",
                "owner_epoch": 10,
                "pane_id": "%7",
                "session_name": session,
                "pane_tty": tty
            }
        });
        let mut state = json!({
            "session_name": "team-authority-merge",
            "active_team_key": "team-authority-merge",
            "teams": {
                "team-authority-merge": entry.clone(),
                "sibling": entry.clone()
            }
        });
        state["teams"][CURRENT_TEAM_ALIAS] = entry;
        state
    }

    #[test]
    fn fresh_caller_vacant_claim_does_not_overwrite_a_concurrent_winner() {
        let ws = temp_ws();
        let incoming = ownership_projection("caller-session", "/dev/caller");
        let key = "team-authority-merge";
        save_runtime_state_with_receiver_authority_and_expected(
            &ws,
            &incoming,
            key,
            &Value::Null,
            &Value::Null,
        )
        .unwrap();
        let committed = std::fs::read(runtime_state_path(&ws)).unwrap();
        assert_eq!(
            read_state(&ws)["teams"][key]["leader_receiver"]["session_name"],
            json!("caller-session")
        );
        let error = save_runtime_state_with_receiver_authority_and_expected(
            &ws,
            &incoming,
            key,
            &Value::Null,
            &Value::Null,
        )
        .unwrap_err();
        assert!(matches!(error, StateError::SaveConflict(_)));
        assert_eq!(std::fs::read(runtime_state_path(&ws)).unwrap(), committed);
        std::fs::remove_dir_all(ws).unwrap();
    }

    #[test]
    fn fresh_caller_does_not_treat_corrupt_existing_state_as_vacant() {
        for raw in [
            "not json",
            "null",
            "[]",
            "{\"teams\":{\"team-authority-merge\":null}}",
        ] {
            let ws = temp_ws();
            std::fs::create_dir_all(runtime_dir(&ws)).unwrap();
            std::fs::write(runtime_state_path(&ws), raw).unwrap();
            let error = save_runtime_state_with_receiver_authority_and_expected(
                &ws,
                &ownership_projection("caller-session", "/dev/caller"),
                "team-authority-merge",
                &Value::Null,
                &Value::Null,
            )
            .unwrap_err();
            assert!(
                matches!(error, StateError::SaveConflict(_)),
                "{raw}: {error}"
            );
            assert_eq!(
                std::fs::read_to_string(runtime_state_path(&ws)).unwrap(),
                raw
            );
            std::fs::remove_dir_all(ws).unwrap();
        }
    }

    #[test]
    fn equal_epoch_ordinary_writer_preserves_latest_receiver_observation() {
        let mut incoming = ownership_projection("stale-session", "/dev/stale");
        let latest = ownership_projection("refreshed-session", "/dev/refreshed");
        apply_persist_merge_contract(&mut incoming, &latest, &BTreeSet::new()).unwrap();

        assert_eq!(
            incoming.pointer("/teams/team-authority-merge/leader_receiver/session_name"),
            Some(&json!("refreshed-session"))
        );
        assert_eq!(
            incoming.pointer("/teams/team-authority-merge/leader_receiver/pane_tty"),
            Some(&json!("/dev/refreshed"))
        );
        assert_eq!(
            incoming["teams"][CURRENT_TEAM_ALIAS]["leader_receiver"]["session_name"],
            json!("refreshed-session")
        );
        assert_eq!(
            incoming["teams"]["sibling"]["leader_receiver"]["session_name"],
            json!("refreshed-session")
        );
    }

    #[test]
    fn equal_epoch_receiver_authority_keeps_incoming_refresh() {
        let mut incoming = ownership_projection("refreshed-session", "/dev/refreshed");
        let latest = ownership_projection("stale-session", "/dev/stale");
        let receiver_updates = BTreeSet::from(["team-authority-merge".to_string()]);
        apply_persist_merge_contract(&mut incoming, &latest, &receiver_updates).unwrap();

        assert_eq!(
            incoming.pointer("/teams/team-authority-merge/leader_receiver/session_name"),
            Some(&json!("refreshed-session"))
        );
        assert_eq!(
            incoming.pointer("/teams/team-authority-merge/leader_receiver/pane_tty"),
            Some(&json!("/dev/refreshed"))
        );
        assert_eq!(
            incoming["teams"][CURRENT_TEAM_ALIAS]["leader_receiver"]["session_name"],
            json!("refreshed-session"),
            "current alias must inherit the active team's receiver authority"
        );
        assert_eq!(
            incoming["teams"]["sibling"]["leader_receiver"]["session_name"],
            json!("stale-session"),
            "team-scoped receiver authority must not overwrite a sibling's latest tuple"
        );
    }

    fn seed_owner(epoch: u64) -> Value {
        json!({
            "pane_id": "%42",
            "provider": "pi",
            "leader_session_uuid": "uuid-seed",
            "owner_epoch": epoch,
            "claimed_via": "quick-start"
        })
    }

    fn seed_receiver(epoch: u64) -> Value {
        json!({
            "mode": "direct_tmux",
            "status": "attached",
            "pane_id": "%42",
            "provider": "pi",
            "leader_session_uuid": "uuid-seed",
            "owner_epoch": epoch
        })
    }

    fn takeover_owner(epoch: u64) -> Value {
        json!({
            "pane_id": "%99",
            "provider": "codex",
            "leader_session_uuid": "uuid-other",
            "owner_epoch": epoch,
            "claimed_via": "claim-leader"
        })
    }

    fn takeover_receiver(epoch: u64) -> Value {
        json!({
            "mode": "direct_tmux",
            "status": "attached",
            "pane_id": "%99",
            "provider": "codex",
            "leader_session_uuid": "uuid-other",
            "owner_epoch": epoch,
            "tmux_socket": "/tmp/other"
        })
    }

    fn team_state_with_binding(ws: &Path, owner: Value, receiver: Value, epoch: u64) -> Value {
        json!({
            "workspace": ws.display().to_string(),
            "active_team_key": "fresh",
            "team_key": "fresh",
            "session_name": "team-fresh",
            "agents": {"sol": {"status": "running"}},
            "teams": {
                "fresh": {
                    "team_key": "fresh",
                    "session_name": "team-fresh",
                    "agents": {"sol": {"status": "running"}},
                    "team_owner": owner,
                    "leader_receiver": receiver,
                    "owner_epoch": epoch
                }
            }
        })
    }

    fn tombstone_incoming(ws: &Path, epoch: u64) -> Value {
        let mut incoming =
            team_state_with_binding(ws, seed_owner(epoch), seed_receiver(epoch), epoch);
        incoming["teams"]["fresh"]["team_owner"] = Value::Null;
        incoming["teams"]["fresh"]["leader_receiver"] = Value::Null;
        incoming
    }

    fn assert_fresh_binding(persisted: &Value, owner: &Value, receiver: &Value, epoch: u64) {
        assert_eq!(&persisted["teams"]["fresh"]["team_owner"], owner);
        assert_eq!(&persisted["teams"]["fresh"]["leader_receiver"], receiver);
        assert_eq!(persisted["teams"]["fresh"]["owner_epoch"], json!(epoch));
    }

    fn persisted_fresh_owner(ws: &Path) -> Value {
        load_runtime_state(ws).unwrap()["teams"]["fresh"]["team_owner"].clone()
    }

    #[test]
    fn exact_seed_cleanup_ignores_pre_lock_cache_and_equality_fast_path() {
        let ws = temp_ws();
        save_runtime_state(
            &ws,
            &team_state_with_binding(&ws, seed_owner(1), seed_receiver(1), 1),
        )
        .unwrap();
        let incoming = load_runtime_state(&ws).unwrap();
        let seed = persisted_fresh_owner(&ws);
        save_runtime_state_with_receiver_authority(&ws, &incoming, "fresh", Some(&seed)).unwrap();
        let persisted = load_runtime_state(&ws).unwrap();
        assert!(
            persisted
                .pointer("/teams/fresh/team_owner")
                .is_some_and(Value::is_null),
            "cache/equality hit must not skip exact-seed cleanup; got {}",
            persisted["teams"]["fresh"]["team_owner"]
        );
        assert_eq!(persisted["teams"]["fresh"]["owner_epoch"], json!(1));
    }

    #[test]
    fn lock_held_exact_seed_cleanup_clears_matching_owner_without_epoch_bump() {
        let ws = temp_ws();
        save_runtime_state(
            &ws,
            &team_state_with_binding(&ws, seed_owner(1), seed_receiver(1), 1),
        )
        .unwrap();
        let seed = persisted_fresh_owner(&ws);
        save_runtime_state_with_receiver_authority(
            &ws,
            &tombstone_incoming(&ws, 1),
            "fresh",
            Some(&seed),
        )
        .unwrap();
        let persisted = load_runtime_state(&ws).unwrap();
        assert!(
            persisted
                .pointer("/teams/fresh/team_owner")
                .is_some_and(Value::is_null),
            "exact seed must be cleared; got {}",
            persisted["teams"]["fresh"]["team_owner"]
        );
        assert!(
            persisted
                .pointer("/teams/fresh/leader_receiver")
                .is_some_and(Value::is_null)
        );
        assert_eq!(
            persisted["teams"]["fresh"]["owner_epoch"],
            json!(1),
            "cleanup must not bump epoch past a same-epoch concurrent owner"
        );
    }

    #[test]
    fn lock_held_exact_seed_cleanup_preserves_equal_epoch_concurrent_binding() {
        let ws = temp_ws();
        save_runtime_state(
            &ws,
            &team_state_with_binding(&ws, seed_owner(1), seed_receiver(1), 1),
        )
        .unwrap();
        let seed = persisted_fresh_owner(&ws);
        save_runtime_state_with_receiver_authority(
            &ws,
            &team_state_with_binding(&ws, takeover_owner(1), takeover_receiver(1), 1),
            "fresh",
            None,
        )
        .unwrap();
        let expected = load_runtime_state(&ws).unwrap();
        assert_fresh_binding(&expected, &takeover_owner(1), &takeover_receiver(1), 1);
        save_runtime_state_with_receiver_authority(
            &ws,
            &tombstone_incoming(&ws, 1),
            "fresh",
            Some(&seed),
        )
        .unwrap();
        assert_fresh_binding(
            &load_runtime_state(&ws).unwrap(),
            &expected["teams"]["fresh"]["team_owner"],
            &expected["teams"]["fresh"]["leader_receiver"],
            1,
        );
    }

    #[test]
    fn lock_held_exact_seed_receiver_cleanup_preserves_same_owner_receiver_update() {
        let ws = temp_ws();
        save_runtime_state(
            &ws,
            &team_state_with_binding(&ws, seed_owner(1), seed_receiver(1), 1),
        )
        .unwrap();
        let seed = persisted_fresh_owner(&ws);
        let seeded_receiver = load_runtime_state(&ws).unwrap()["teams"]["fresh"]
            ["leader_receiver"]
            .clone();
        let mut winner = team_state_with_binding(&ws, seed_owner(1), takeover_receiver(1), 1);
        winner["teams"]["fresh"]["team_owner"] = seed.clone();
        save_runtime_state_with_receiver_authority(&ws, &winner, "fresh", None).unwrap();
        save_runtime_state_with_exact_owner_receiver_cleanup(
            &ws,
            &tombstone_incoming(&ws, 1),
            "fresh",
            &seed,
            &seeded_receiver,
        )
        .unwrap();
        assert_fresh_binding(
            &load_runtime_state(&ws).unwrap(),
            &seed,
            &takeover_receiver(1),
            1,
        );
    }

    #[test]
    fn lock_held_exact_seed_cleanup_preserves_epoch2_takeover_binding() {
        let ws = temp_ws();
        save_runtime_state(
            &ws,
            &team_state_with_binding(&ws, seed_owner(1), seed_receiver(1), 1),
        )
        .unwrap();
        let seed = persisted_fresh_owner(&ws);
        save_runtime_state(
            &ws,
            &team_state_with_binding(&ws, takeover_owner(2), takeover_receiver(2), 2),
        )
        .unwrap();
        let expected = load_runtime_state(&ws).unwrap();
        save_runtime_state_with_receiver_authority(
            &ws,
            &tombstone_incoming(&ws, 1),
            "fresh",
            Some(&seed),
        )
        .unwrap();
        assert_fresh_binding(
            &load_runtime_state(&ws).unwrap(),
            &expected["teams"]["fresh"]["team_owner"],
            &expected["teams"]["fresh"]["leader_receiver"],
            2,
        );
    }

    #[test]
    fn state_save_lock_serializes_raw_writer_and_prune_reader() {
        let ws = temp_ws();
        save_runtime_state(&ws, &json!({"teams": {"fresh": {}}})).unwrap();
        let lock = acquire_state_save_lock(&ws, 2.0).unwrap();

        let writer_ws = ws.clone();
        let writer = std::thread::spawn(move || {
            save_runtime_state_without_migrations(&writer_ws, &json!({"teams": {"fresh": {}}}))
        });
        std::thread::sleep(Duration::from_millis(100));
        assert!(!writer.is_finished(), "raw writer must share state-save lock");
        drop(lock);
        writer.join().unwrap().unwrap();

        let lock = acquire_state_save_lock(&ws, 2.0).unwrap();
        let reader_ws = ws.clone();
        let reader = std::thread::spawn(move || {
            with_runtime_state_lock_without_migrations(&reader_ws, |state| state.is_some())
        });
        std::thread::sleep(Duration::from_millis(100));
        assert!(!reader.is_finished(), "prune reader must use state-save lock");
        drop(lock);
        assert!(reader.join().unwrap().unwrap());
    }
}
