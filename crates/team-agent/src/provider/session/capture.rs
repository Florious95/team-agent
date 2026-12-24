//! ---
//! purpose: 会话捕获通道——把「席位有 pending id 但还没有权威会话」这件事，经扫描候选 + 分配器，收敛成 state 上的原子四元组(session_id + rollout_path + captured_at + captured_via)，收敛不了就写明确的诊断态
//! contract:
//!   provides:
//!     - name: capture_missing_provider_sessions_once
//!       what: 单次捕获通道:挑 pending 席位 → adapter 扫候选 → 分配 → 写四元组或写 ambiguous/identity_mismatch/transcript_missing
//!     - name: converge_missing_provider_sessions
//!       what: 破坏性生命周期门用的有界收敛屏障:显式 deadline + poll_interval，反复调上一函数直到无缺口或超预算
//!     - name: recover_resume_session_from_events
//!       what: 从 event log 的 session.captured 记录补回缺失的四元组，captured_via=event_log_repair
//!     - name: incomplete_resumable_agent_ids
//!       what: 列出「provider 支持 resume 但四元组不完整」的席位 id，已排序
//!     - name: incomplete_interacted_resumable_agent_ids
//!       what: 上一条再筛「有过 first_send_at」的子集
//!     - name: CapturePassReport
//!       what: 单次捕获的结果面:changed/pending/assigned/ambiguous/identity_mismatches/capture_failures/candidate_count_by_agent/transcript_missing
//!     - name: SessionConvergence
//!       what: 收敛结果:converged 是否达成、changed、剩余 missing、预算与实耗
//!     - name: SessionConvergenceProgress
//!       what: 每轮回调给调用方的进度快照
//!     - name: SESSION_CAPTURE_CONVERGENCE_DEADLINE_MS
//!       what: 默认收敛预算 12s(restart 复用同一常量)
//!     - name: SESSION_CAPTURE_CONVERGENCE_POLL_MS
//!       what: 默认轮询间隔 250ms
//!   requires:
//!     - name: crate::provider::ProviderAdapter
//!       what: 候选扫描一律经 adapter.capture_session_candidates，本文件不直接读 provider 存档
//!     - name: crate::state::identity_keys::SessionAttributionKey
//!       what: 分配器的 claimed 键空间(Session/Transcript × team-scoped/global)
//!     - name: crate::event_log::EventLog
//!       what: event-log 修复通道的事实源
//! boundary:
//!   - 四元组是原子的:缺 session_id 或 rollout_path 就整条不写，宁可留 pending 也不写半条
//!   - 不发事件——transcript_missing 只进报告，事件由 coordinator tick 节流发出
//!   - 不启动/销毁席位，不决定 restart 走向;只提供事实与诊断态
//!   - capture_state 只是诊断字段，写它不等于写权威四元组
//!   - 歧义只在 finalize_ambiguous=true 的那一趟才落盘;收敛超时的那趟不 finalize
//!
//! maturity: wired
//! ---
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::provider::wire::{is_claude_family, parse_provider};
use crate::provider::{
    CaptureSessionContext, CapturedSession, CapturedSessionCandidate, Provider, ProviderAdapter,
    ProviderError, SessionId,
};
use crate::state::identity_keys::SessionAttributionKey;

pub const SESSION_CAPTURE_CONVERGENCE_DEADLINE_MS: u64 = 12_000;
pub const SESSION_CAPTURE_CONVERGENCE_POLL_MS: u64 = 250;
pub const RESTART_SESSION_CONVERGENCE_DEADLINE_MS: u64 = SESSION_CAPTURE_CONVERGENCE_DEADLINE_MS;
pub const RESTART_SESSION_CONVERGENCE_POLL_MS: u64 = SESSION_CAPTURE_CONVERGENCE_POLL_MS;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CapturePassReport {
    pub changed: bool,
    pub pending: Vec<String>,
    pub assigned: Vec<String>,
    pub ambiguous: Vec<AmbiguousSessionCapture>,
    pub identity_mismatches: Vec<SessionIdentityMismatch>,
    pub capture_failures: Vec<SessionCaptureFailure>,
    pub candidate_count_by_agent: BTreeMap<String, usize>,
    /// 0.4.6 Stage 3: agents that transitioned into the
    /// `transcript_missing` capture_state during this pass. The caller
    /// (coordinator tick) emits a throttled
    /// `provider.session.transcript_missing` event for each entry.
    pub transcript_missing: Vec<TranscriptMissing>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionCaptureFailure {
    pub agent_id: String,
    pub error: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AmbiguousSessionCapture {
    pub agent_id: String,
    pub spawn_cwd: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionIdentityMismatch {
    pub agent_id: String,
    pub expected_agent_id: String,
    pub embedded_agent_id: String,
    pub session_id: Option<String>,
    pub rollout_path: Option<String>,
    pub spawn_cwd: String,
}

/// 0.4.6 Stage 3: information emitted when a pending agent transitions
/// into the `transcript_missing` capture_state. Carries the diagnostic
/// fields the caller uses to write the
/// `provider.session.transcript_missing` event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscriptMissing {
    pub agent_id: String,
    pub spawn_cwd: String,
    pub spawn_epoch: u64,
    pub expected_session_id: Option<String>,
    pub candidate_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionConvergence {
    pub converged: bool,
    pub changed: bool,
    pub missing: Vec<String>,
    pub deadline: std::time::Duration,
    pub elapsed: std::time::Duration,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionConvergenceProgress {
    pub iteration: u64,
    pub elapsed_ms: u128,
    pub deadline_ms: u128,
    pub remaining_ms: u128,
    pub changed: bool,
    pub assigned: Vec<String>,
    pub missing: Vec<String>,
    pub required_missing_agent_ids: Vec<String>,
    pub pending_agent_ids: Vec<String>,
    pub candidate_count_by_agent: BTreeMap<String, usize>,
}

/// Bounded session convergence barrier for destructive lifecycle gates.
///
/// This is intentionally not one opportunistic capture pass and not an
/// unbounded wait: callers must pass an explicit `deadline` and `poll_interval`.
/// Each poll runs the shared allocator once, reports progress, and sleeps until
/// either all required agents have provider sessions or the deadline expires.
/// ---
/// purpose: 有界收敛屏障——在显式预算内反复跑单次捕获，直到调用方指定的必需席位都拿到会话，或预算耗尽
/// params:
///   state: 就地修改的 state JSON;每轮的写入都直接落在它上面
///   adapter_for: provider → adapter 的工厂
///   deadline: 总预算;绝不无限等待
///   poll_interval: 轮询间隔;同时用作单次捕获的 timeout(取秒数，至少 1)
///   missing_agent_ids: 由调用方定义「谁必须有会话」——本函数不自己判定必需集
///   progress: 每轮回调;返回 Err 即整体中止并把该错误上抛
/// returns: converged=true 表示 missing 已空;converged=false 表示预算到期仍有缺口，两者都是正常返回而非错误
/// errors: 单次捕获的 ProviderError 与 progress 回调的错误都被转成 String 上抛
/// contract:
///   provides:
///     - name: converge_missing_provider_sessions
///       what: 只有 missing 清空后才会补跑一趟 finalize_ambiguous=true;超时路径不补跑
/// boundary:
///   - 不是机会式单次捕获，也不是无界等待——预算必须由调用方显式给出
///   - 超时返回时歧义态未被 finalize:行上不会出现 attribution_ambiguous 标记;capture_state 保持前值(可能缺失)——非歧义的 pending 席位仍会被单次捕获写成 pending_first_turn / pending_context_fork / transcript_missing，这不受 finalize 开关控制
///   - progress 只报告不决策;是否继续由预算决定
/// ---
pub fn converge_missing_provider_sessions<F, M, P>(
    state: &mut Value,
    adapter_for: &mut F,
    deadline: std::time::Duration,
    poll_interval: std::time::Duration,
    mut missing_agent_ids: M,
    mut progress: P,
) -> Result<SessionConvergence, String>
where
    F: FnMut(Provider) -> Box<dyn ProviderAdapter>,
    M: FnMut(&Value) -> Vec<String>,
    P: FnMut(SessionConvergenceProgress) -> Result<(), String>,
{
    let start = std::time::Instant::now();
    let deadline_at = start + deadline;
    let mut changed = false;
    let mut iteration = 0_u64;
    loop {
        let timeout_s = poll_interval.as_secs().max(1);
        let required_missing = missing_agent_ids(state);
        let report = capture_missing_provider_sessions_once(state, adapter_for, false, timeout_s)
            .map_err(|e| e.to_string())?;
        changed |= report.changed;
        let missing = missing_agent_ids(state);
        progress(SessionConvergenceProgress {
            iteration,
            elapsed_ms: start.elapsed().as_millis(),
            deadline_ms: deadline.as_millis(),
            remaining_ms: deadline_at
                .saturating_duration_since(std::time::Instant::now())
                .as_millis(),
            changed: report.changed,
            assigned: report.assigned,
            missing: missing.clone(),
            required_missing_agent_ids: required_missing,
            pending_agent_ids: missing.clone(),
            candidate_count_by_agent: report.candidate_count_by_agent.clone(),
        })?;
        if missing.is_empty() {
            if !report.ambiguous.is_empty() {
                let final_report =
                    capture_missing_provider_sessions_once(state, adapter_for, true, timeout_s)
                        .map_err(|e| e.to_string())?;
                changed |= final_report.changed;
            }
            return Ok(SessionConvergence {
                converged: true,
                changed,
                missing,
                deadline,
                elapsed: start.elapsed(),
            });
        }
        let now = std::time::Instant::now();
        if now >= deadline_at {
            return Ok(SessionConvergence {
                converged: false,
                changed,
                missing: missing_agent_ids(state),
                deadline,
                elapsed: start.elapsed(),
            });
        }
        std::thread::sleep(std::cmp::min(
            poll_interval,
            deadline_at.saturating_duration_since(now),
        ));
        iteration += 1;
    }
}

/// ---
/// purpose: 跑一趟捕获——为每个还缺权威会话的席位扫候选、经分配器定归属，把能确定的写成原子四元组，把不能确定的写成诊断态
/// params:
///   state: 就地修改的 state JSON;无 agents 对象时直接返回空报告
///   adapter_for: provider → adapter 的工厂;扫描一律经 adapter
///   finalize_ambiguous: false 时歧义只进报告不落盘;true 时才把 attribution_ambiguous / capture_state 写进 agent 行
///   timeout_s: 传给 adapter.capture_session_candidates 的单席位扫描预算
/// returns: CapturePassReport;changed 表示 state 被改过，调用方据此决定是否持久化
/// errors: 当前实现不产生 Err(Result 签名为与调用方同形);取不到 agents 视图返回空报告;单席位扫描失败进 capture_failures 且该席位保持 pending，不中断整趟
/// contract:
///   provides:
///     - name: capture_missing_provider_sessions_once
///       what: 写权威四元组的唯一常规通道(另一条是 event-log 修复)
/// boundary:
///   - 除精确匹配的 Claude 分叉会话外，候选的 embedded worker id 与本席位不符时拒收
///   - 候选 session id 与 pending expected id 不符 → 记 ambiguous 并跳过，绝不写会话
///   - _pending_session_id 与行上 session_id 不一致时不 stamp captured——重开在途，旧会话不得被宣告为新席位的权威
///   - 不发事件;transcript_missing 只进报告
/// ---
pub fn capture_missing_provider_sessions_once<F>(
    state: &mut Value,
    adapter_for: &mut F,
    finalize_ambiguous: bool,
    timeout_s: u64,
) -> Result<CapturePassReport, ProviderError>
where
    F: FnMut(Provider) -> Box<dyn ProviderAdapter>,
{
    capture_sessions_once(state, adapter_for, finalize_ambiguous, timeout_s, None)
}

/// Read-only admission may recover one stopped seat's verifiable backing. All
/// attribution and collision guards still run; sibling captures stay in a clone.
pub(crate) fn captured_start_row(state: &Value, id: &str) -> Result<Value, ProviderError> {
    let mut candidate = state.clone();
    capture_sessions_once(
        &mut candidate,
        &mut crate::provider::get_adapter,
        false,
        1,
        Some(id),
    )?;
    Ok(candidate["agents"][id].clone())
}

const CAPTURE_FIELDS: &[&str] = &[
    "session_id",
    "rollout_path",
    "captured_at",
    "captured_via",
    "attribution_confidence",
    "attribution_ambiguous",
    "capture_state",
    "_pending_session_id",
];

pub(crate) fn same_capture_incarnation(current: &Value, expected: &Value) -> bool {
    current.is_object()
        && expected.is_object()
        && [
            "provider",
            "pane_pid",
            "pane_birth_identity",
            "pane_id",
            "spawned_at",
            "spawn_epoch",
            "contract_instance",
            "generation",
            "pi_rpc",
        ]
        .iter()
        .all(|key| current.get(*key) == expected.get(*key))
        && (expected["session_id"].is_null() || current["session_id"] == expected["session_id"])
}

/// Read only a bounded tail of the seat's recorded file. Pi and Codex bind it
/// by the session header; Claude identifies the session on each user turn.
fn session_tail(provider: &str, path: &std::path::Path, id: &str) -> Option<Vec<u8>> {
    use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
    if !path.is_absolute() || !matches!(provider, "pi" | "claude" | "codex") { return None; }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)] {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let mut file = options.open(path).ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() { return None; }
    if provider != "claude" {
        let mut first = String::new();
        BufReader::new((&mut file).take(64 * 1024)).read_line(&mut first).ok()?;
        let header: Value = serde_json::from_str(first.strip_suffix('\n')?).ok()?;
        if !(provider == "pi" && header["type"] == "session" && header["id"] == id
            || provider == "codex" && header["type"] == "session_meta" && header["payload"]["id"] == id) { return None; }
    }
    const CAP: u64 = 1024 * 1024;
    let start = metadata.len().saturating_sub(CAP);
    file.seek(SeekFrom::Start(start.saturating_sub(1))).ok()?;
    let mut bytes = Vec::new();
    file.take(metadata.len() - start.saturating_sub(1)).read_to_end(&mut bytes).ok()?;
    if start != 0 {
        let partial = bytes.iter().position(|b| *b == b'\n')?;
        bytes.drain(..=partial);
    }
    Some(bytes)
}

/// Claude can serialize one folded paste instead of its literal payload.
fn matches_user_text(provider: &str, content: &str, text: &str) -> bool {
    if content == text {
        return true;
    }
    if provider != "claude" {
        return false;
    }
    let Some((id, wrapped)) = content
        .trim_matches('\n')
        .strip_prefix("<pasted_content id=\"")
        .and_then(|rest| rest.split_once("\">"))
    else {
        return false;
    };
    if id.is_empty()
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
    {
        return false;
    }
    // Claude 2.1.354 repeats the paste id in the closing tag. Strip only
    // the matched wrapper and its framing newlines, never payload whitespace.
    let Some(body) = wrapped
        .strip_suffix("</pasted_content>")
        .or_else(|| wrapped.strip_suffix(&format!("</pasted_content id=\"{id}\">")))
    else {
        return false;
    };
    body == text || body.strip_prefix('\n').and_then(|s| s.strip_suffix('\n')) == Some(text)
}

/// A missing or foreign transcript, an assistant echo, or a partial/old turn
/// is not evidence. Never match substrings or concatenate non-text blocks.
pub(crate) fn recorded_user_turn(row: &Value, provider: &str, text: &str, submitted_at_ms: i64) -> bool {
    count_recorded_user_turns(row, provider, text, submitted_at_ms, 1, |_| true) != 0
}

pub(crate) fn count_recorded_user_turns(
    row: &Value, provider: &str, text: &str, submitted_at_ms: i64, limit: usize,
    eligible: impl Fn(&Value) -> bool,
) -> usize {
    let Some(id) = ["session_id", "provider_session_id", "leader_session_uuid"].into_iter()
        .find_map(|key| row[key].as_str().filter(|id| !id.is_empty())) else { return 0 };
    let Some(bytes) = row["rollout_path"].as_str().and_then(|path| session_tail(provider, path.as_ref(), id)) else { return 0 };
    let Some(submitted) = chrono::DateTime::from_timestamp_millis(submitted_at_ms) else { return 0 };
    bytes.split_inclusive(|b| *b == b'\n').filter(|line| line.ends_with(b"\n"))
        .filter_map(|line| serde_json::from_slice::<Value>(line).ok()).filter(|turn| {
            let message = match provider {
                "pi" if turn["type"] == "message" => &turn["message"],
                "claude" if turn["type"] == "user" && turn["sessionId"] == id && turn["isMeta"] != true => &turn["message"],
                "codex" if turn["type"] == "response_item" && turn["payload"]["type"] == "message" => &turn["payload"],
                _ => return false,
            };
            if message["role"] != "user" || turn["timestamp"].as_str()
                .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                .is_none_or(|time| time <= submitted) || !eligible(message) { return false; }
            let content = &message["content"];
            let matches = |content: &str| matches_user_text(provider, content, text);
            content.as_str().is_some_and(matches)
                || content.as_array().is_some_and(|blocks| {
                    blocks
                        .iter()
                        .map(|block| match block["type"].as_str()? {
                            "text" | "input_text" => block["text"].as_str(),
                            _ => None,
                        })
                        .collect::<Option<String>>()
                        .as_deref()
                        .is_some_and(matches)
                })
        }).take(limit).count()
}

pub(crate) fn apply_capture_delta(current: &mut Value, captured: &Value) {
    let Some(row) = current.as_object_mut() else {
        return;
    };
    for key in CAPTURE_FIELDS {
        if let Some(value) = captured.get(*key) {
            row.insert((*key).into(), value.clone());
        } else {
            row.remove(*key);
        }
    }
}

/// A native delivery or durable result records history, but never starts a
/// legacy backing-file scan or assigns a session to a different generation.
pub(crate) fn record_native_history(
    workspace: &std::path::Path, team: &str, id: &str, expected: &Value, result_at: bool,
) -> Result<(), String> {
    use crate::state::repository::{StateRepository, StateWriteIntent};
    #[cfg(unix)]
    let rpc = (result_at && crate::pi_rpc::selected(expected) && expected["session_id"].is_null())
        .then(|| crate::lifecycle::launch::rpc_worker::probe(workspace, team, id, expected).ok())
        .flatten()
        .and_then(|probe| rpc_session(expected, &probe));
    StateRepository::new(workspace).commit_messaging_checked(
        StateWriteIntent::MessagingDeliveryState { owner_team_id: Some(team) },
        |state| {
            if let Some(row) = state["agents"].get_mut(id).filter(|row| same_capture_incarnation(row, expected)) {
                #[cfg(unix)]
                if row["session_id"].is_null() {
                    if let (Some(captured), Some(obj)) = (&rpc, row.as_object_mut()) {
                        apply_captured_session(obj, captured);
                    }
                }
                let key = if result_at { "last_result_at" } else { "first_send_at" };
                if result_at || row[key].is_null() {
                    row[key] = serde_json::json!(chrono::Utc::now().to_rfc3339());
                }
            }
            Ok(())
        },
    ).map_err(|error| error.to_string())
}

/// Older Claude forks only recorded the native fork in their spawn event.
pub(crate) fn backfill_claude_fork_sessions(
    workspace: &Path,
    state: &mut Value,
    ids: Option<&[&str]>,
) {
    let Some(agents) = state.get_mut("agents").and_then(Value::as_object_mut) else {
        return;
    };
    let mut events = None;
    for (id, row) in agents {
        let Some(pending) = row["_pending_session_id"].as_str().filter(|s| !s.is_empty()) else {
            continue;
        };
        if ids.is_some_and(|ids| !ids.contains(&id.as_str()))
            || !row["forked_session_id"].is_null()
            || !resumable_capture_provider(row, &mut crate::provider::get_adapter, false)
                .is_some_and(is_claude_family)
        {
            continue;
        }
        let events = events.get_or_insert_with(|| {
            crate::event_log::EventLog::new(workspace)
                .tail(0)
                .unwrap_or_default()
        });
        if events.iter().rev().any(|event| {
            event["event"] == crate::event_log::PROVIDER_WORKER_SPAWN_ARGV
                && event["agent_id"] == id.as_str()
                && event["expected_session_id"] == pending
                && event["argv"]
                    .as_array()
                    .is_some_and(|args| args.iter().any(|arg| arg == "--fork-session"))
        }) {
            row["forked_session_id"] = pending.into();
        }
    }
}

/// Successful physical delivery is the observation boundary, not inbox storage
/// or queue acceptance. Metadata failure never changes the delivery receipt.
pub(crate) fn observe_physical_delivery(
    workspace: &std::path::Path,
    team: Option<&str>,
    expected: &Value,
    sender: &str,
    recipient: &str,
) -> Result<(), String> {
    use crate::state::repository::{StateRepository, StateWriteIntent};
    let mut observed = expected.clone();
    let mut ids = Vec::new();
    for id in [recipient, sender] {
        let Some(row) = observed
            .get_mut("agents")
            .and_then(|agents| agents.get_mut(id))
        else {
            continue;
        };
        if id == "leader" || !row.is_object() || ids.contains(&id) {
            continue;
        }
        #[cfg(unix)]
        if crate::contract_runtime::framework::is_contract(row) {
            continue;
        }
        // During native migration the old legacy row deliberately remains
        // unchanged until commit. Native egress must not stamp that old cohort.
        #[cfg(unix)]
        if id == sender {
            let unclaimed = team.and_then(|team| {
                let seat = team_agent_contract::contract::types::SeatId::new(id).ok()?;
                crate::contract_runtime::backend::seat_authority_absent(workspace, team, &seat).ok()
            });
            if unclaimed != Some(true) {
                continue;
            }
        }
        if row["first_send_at"].is_null() {
            row["first_send_at"] = serde_json::json!(chrono::Utc::now().to_rfc3339());
        }
        ids.push(id);
    }
    if ids.is_empty() {
        return Ok(());
    }
    // One bounded pass, outside the state lock; no convergence wait on a send.
    backfill_claude_fork_sessions(workspace, &mut observed, Some(&ids));
    capture_missing_provider_sessions_once(
        &mut observed,
        &mut crate::provider::get_adapter,
        false,
        1,
    )
    .map_err(|error| error.to_string())?;
    let team = team.ok_or("session observation requires a canonical team")?;
    StateRepository::new(workspace)
        .commit_messaging_checked(
            StateWriteIntent::MessagingDeliveryState {
                owner_team_id: Some(team),
            },
            |state| {
                for id in ids {
                    let Some(row) = state
                        .get_mut("agents")
                        .and_then(|agents| agents.get_mut(id))
                    else {
                        continue;
                    };
                    if !same_capture_incarnation(row, &expected["agents"][id]) {
                        continue;
                    }
                    if row["first_send_at"].is_null() {
                        row["first_send_at"] = observed["agents"][id]["first_send_at"].clone();
                    }
                    let fork = &observed["agents"][id]["forked_session_id"];
                    if fork.is_string()
                        && row["forked_session_id"].is_null()
                        && row["_pending_session_id"] == *fork
                    {
                        row["forked_session_id"] = fork.clone();
                    }
                    // Never overwrite a concurrent capture with an uncaptured snapshot.
                    if observed["agents"][id]["capture_state"] == "captured"
                        && (row["session_id"].is_null()
                            || row["session_id"] == observed["agents"][id]["session_id"])
                    {
                        apply_capture_delta(row, &observed["agents"][id]);
                    }
                }
                Ok(())
            },
        )
        .map_err(|error| error.to_string())
}

/// An RPC session path is only a hint until the exact native header exists.
/// In particular, never substitute a newer file found by a directory scan.
#[cfg(unix)]
pub(crate) fn rpc_backing(row: &Value, path: &Path, session: &SessionId) -> bool {
    let Some(root) = row["claude_projects_root"]
        .as_str()
        .and_then(|r| Path::new(r).canonicalize().ok())
    else {
        return false;
    };
    let Some(cwd) = row["spawn_cwd"].as_str().map(Path::new) else {
        return false;
    };
    path.is_absolute()
        && path.symlink_metadata().is_ok_and(|m| m.is_file())
        && path.canonicalize().is_ok_and(|p| p.starts_with(root))
        && crate::provider::session_scan::pi::validate_exact_backing(path, session, cwd).is_ok()
}

#[cfg(unix)]
fn rpc_candidate(
    state: &Value,
    row: &Value,
    item: &PendingSessionCapture,
) -> Option<CapturedSessionCandidate> {
    let ctx = &item.context;
    let team = crate::state::projection::team_state_key(state);
    let team = row["owner_team_id"].as_str().unwrap_or(&team);
    let workspace = state["workspace"]
        .as_str()
        .map(Path::new)
        .unwrap_or(&ctx.spawn_cwd);
    let probe =
        crate::lifecycle::launch::rpc_worker::probe(workspace, team, &item.agent_id, row).ok()?;
    let captured = rpc_session(row, &probe)?;
    Some(CapturedSessionCandidate {
        captured,
        embedded_agent_id: None,
        positive_agent_id_match: false,
        agent_path_match: false,
    })
}

#[cfg(unix)]
pub(crate) fn capture_before_stop(row: &mut Value, probe: &crate::pi_rpc::Probe) {
    if row["session_id"].is_null() {
        if let Some(captured) = rpc_session(row, probe) {
            if let Some(obj) = row.as_object_mut() {
                apply_captured_session(obj, &captured);
            }
        }
    }
}

#[cfg(unix)]
fn rpc_session(row: &Value, probe: &crate::pi_rpc::Probe) -> Option<CapturedSession> {
    let session = SessionId::new(row["_pending_session_id"].as_str()?);
    let path = probe.session_file.clone()?;
    if session.as_str() != probe.session_id || !rpc_backing(row, &path, &session) {
        return None;
    }
    Some(CapturedSession {
        session_id: Some(session),
        rollout_path: Some(crate::provider::RolloutPath::new(path)),
        captured_via: crate::provider::CaptureVia::FsWatch,
        attribution_confidence: crate::provider::Confidence::High,
        spawn_cwd: probe.cwd.clone(),
    })
}

fn capture_sessions_once<F>(
    state: &mut Value,
    adapter_for: &mut F,
    finalize_ambiguous: bool,
    timeout_s: u64,
    stopped_target: Option<&str>,
) -> Result<CapturePassReport, ProviderError>
where
    F: FnMut(Provider) -> Box<dyn ProviderAdapter>,
{
    let Some(agent_map) = state.get("agents").and_then(Value::as_object) else {
        return Ok(CapturePassReport::default());
    };
    let mut pending = Vec::new();
    let mut capture_failures = Vec::new();
    let mut candidates_by_agent = BTreeMap::new();
    for (agent_id, agent) in agent_map {
        let Some(capture) = pending_session_capture_with_policy(
            agent_id,
            agent,
            adapter_for,
            stopped_target == Some(agent_id.as_str()),
        ) else {
            continue;
        };
        #[cfg(unix)]
        if crate::pi_rpc::selected(agent) {
            let candidates = rpc_candidate(state, agent, &capture).into_iter().collect();
            candidates_by_agent.insert(capture.agent_id.clone(), candidates);
            pending.push(capture);
            continue;
        }
        let adapter = adapter_for(capture.provider);
        let candidates = match adapter.capture_session_candidates(&capture.context, timeout_s) {
            Ok(candidates) => candidates,
            Err(error) => {
                capture_failures.push(SessionCaptureFailure {
                    agent_id: capture.agent_id.clone(),
                    error: error.to_string(),
                });
                pending.push(capture);
                continue;
            }
        };
        candidates_by_agent.insert(capture.agent_id.clone(), candidates);
        pending.push(capture);
    }

    let pending_ids = pending
        .iter()
        .map(|item| item.agent_id.clone())
        .collect::<BTreeSet<_>>();
    let mut claimed = claimed_provider_session_keys(state, agent_map, &pending_ids);
    let (assignments, ambiguous_ids) =
        allocate_session_candidates(&pending, &candidates_by_agent, &mut claimed);

    let Some(agents) = state.get_mut("agents").and_then(Value::as_object_mut) else {
        return Ok(CapturePassReport::default());
    };
    let mut report = CapturePassReport {
        pending: pending.iter().map(|item| item.agent_id.clone()).collect(),
        capture_failures,
        candidate_count_by_agent: candidates_by_agent
            .iter()
            .map(|(agent_id, candidates)| (agent_id.clone(), candidates.len()))
            .collect(),
        ..CapturePassReport::default()
    };
    for item in pending {
        let Some(agent_obj) = agents
            .get_mut(&item.agent_id)
            .and_then(Value::as_object_mut)
        else {
            continue;
        };
        if let Some(candidate) = assignments.get(&item.agent_id) {
            // A native Claude fork copies the ancestor's worker prompt into the child.
            let own_fork = is_claude_family(item.provider)
                && item.context.expected_session_id.as_ref().is_some_and(|id| {
                    agent_obj.get("forked_session_id").and_then(Value::as_str) == Some(id.as_str())
                        && candidate.captured.session_id.as_ref() == Some(id)
                });
            if let Some(embedded_agent_id) = candidate
                .embedded_agent_id
                .as_deref()
                .filter(|embedded| !own_fork && *embedded != item.agent_id.as_str())
            {
                report.identity_mismatches.push(SessionIdentityMismatch {
                    agent_id: item.agent_id.clone(),
                    expected_agent_id: item.agent_id.clone(),
                    embedded_agent_id: embedded_agent_id.to_string(),
                    session_id: candidate
                        .captured
                        .session_id
                        .as_ref()
                        .map(|session| session.as_str().to_string()),
                    rollout_path: candidate
                        .captured
                        .rollout_path
                        .as_ref()
                        .map(|path| path.as_path().to_string_lossy().to_string()),
                    spawn_cwd: item.context.spawn_cwd.to_string_lossy().to_string(),
                });
                if finalize_ambiguous {
                    agent_obj.insert(
                        "capture_state".to_string(),
                        serde_json::json!("session_identity_mismatch"),
                    );
                    agent_obj.insert(
                        "session_identity_mismatch".to_string(),
                        serde_json::json!({
                            "expected_agent_id": item.agent_id,
                            "embedded_agent_id": embedded_agent_id,
                        }),
                    );
                    report.changed = true;
                }
                continue;
            }
            // Stage 1 (identity-boundary unified plan, architect direction
            // 2026-06-23): defensive expected-id guard. The adapter scanner
            // is the primary defence (Claude no longer falls back to same-
            // cwd latest when expected_session_id is set), but the allocator
            // also goes through a one-to-one global pass that could match a
            // wrong candidate if the per-agent list still has stale entries.
            // Refuse to write `session_id`/`rollout_path` when the candidate's
            // session_id is set AND differs from the pending expected_session_id.
            // Capture stays pending; the agent is marked ambiguous so the
            // operator sees it.
            let mismatch = item
                .context
                .expected_session_id
                .as_ref()
                .zip(candidate.captured.session_id.as_ref())
                .is_some_and(|(expected, captured)| expected.as_str() != captured.as_str());
            if mismatch {
                let ambiguity_changed = agent_obj
                    .get("attribution_ambiguous")
                    .and_then(Value::as_bool)
                    != Some(true);
                if !finalize_ambiguous || ambiguity_changed {
                    report.ambiguous.push(AmbiguousSessionCapture {
                        agent_id: item.agent_id.clone(),
                        spawn_cwd: item.context.spawn_cwd.to_string_lossy().to_string(),
                    });
                }
                if finalize_ambiguous && ambiguity_changed {
                    agent_obj.insert("attribution_ambiguous".to_string(), serde_json::json!(true));
                    report.changed = true;
                    // 0.4.6 tuple-atomic contract (audit:93): do NOT write
                    // `captured_at` for ambiguity diagnostics. `captured_at`
                    // is part of the authoritative tuple and may only be
                    // set together with `session_id + rollout_path +
                    // captured_via`. Overloading it as both capture
                    // timestamp and ambiguity timestamp created false
                    // "looks captured" rows. Ambiguity diagnostics live in
                    // the `attribution_ambiguous` flag + events; persist
                    // event log for the timestamp.
                }
                continue;
            }
            // 0.4.6 tuple-atomic contract: apply_captured_session refuses
            // partial candidates (no session_id or no rollout_path). When
            // it returns false, the row stays unchanged; capture re-runs
            // on the next coordinator tick.
            if apply_captured_session(agent_obj, &candidate.captured) {
                report.changed = true;
                report.assigned.push(item.agent_id);
            }
            continue;
        }
        if ambiguous_ids.contains(&item.agent_id) {
            let ambiguity_changed = agent_obj
                .get("attribution_ambiguous")
                .and_then(Value::as_bool)
                != Some(true)
                || agent_obj.get("capture_state").and_then(Value::as_str)
                    != Some("attribution_ambiguous");
            if !finalize_ambiguous || ambiguity_changed {
                report.ambiguous.push(AmbiguousSessionCapture {
                    agent_id: item.agent_id.clone(),
                    spawn_cwd: item.context.spawn_cwd.to_string_lossy().to_string(),
                });
            }
            if finalize_ambiguous && ambiguity_changed {
                agent_obj.insert("attribution_ambiguous".to_string(), serde_json::json!(true));
                agent_obj.insert(
                    "capture_state".to_string(),
                    serde_json::json!("attribution_ambiguous"),
                );
                // 0.4.6 tuple-atomic contract: see comment above. Removed
                // `captured_at` ambiguity write.
                report.changed = true;
            }
            continue;
        }
        // 0.4.6 Stage 3: transcript-ready handshake. For pending agents that
        // are NOT ambiguous and were NOT captured this pass, classify into:
        //   * `captured` — session_id + rollout_path already on row
        //   * `transcript_missing` — trigger event has fired (report_result /
        //     first_send_at / pane_output_advanced) AND elapsed > threshold
        //     AND zero candidates / no backing
        //   * `pending_first_turn` — no verified backing yet, still in grace
        // The state field surfaces in status/diagnose without changing the
        // authoritative tuple contract (we never write session_id without
        // backing). Throttled event emission is done by the caller (tick).
        let has_session = agent_obj
            .get("session_id")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
            && agent_obj
                .get("rollout_path")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty());
        // S1-CAPTURE-001 (0.4.8): a pending_session_id that differs from the
        // on-row session_id means a fresh respawn is in flight — the prior
        // worker's session_id may still be on the row (concurrent capture race,
        // delayed persist, or persist-backfill replay) but the NEW worker has
        // not yet been bound. Stamping capture_state=captured here would
        // falsely declare the OLD session authoritative for the NEW worker
        // pane — the leader/unassigned mis-attribution surfaced in S1-CAPTURE-001
        // gate evidence. Only stamp `captured` when session_id agrees with
        // _pending_session_id (or _pending is absent, meaning no rebind in
        // flight).
        let pending_mismatch = match (
            agent_obj
                .get("_pending_session_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty()),
            agent_obj
                .get("session_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty()),
        ) {
            (Some(pending), Some(current)) => pending != current,
            _ => false,
        };
        #[cfg(unix)]
        let has_session = has_session && !agent_obj.contains_key("pi_rpc");
        if has_session && !pending_mismatch {
            // Captured already — fix state field if drifted.
            if agent_obj.get("capture_state").and_then(Value::as_str) != Some("captured") {
                agent_obj.insert("capture_state".to_string(), serde_json::json!("captured"));
                report.changed = true;
            }
            continue;
        }
        let candidate_count = report
            .candidate_count_by_agent
            .get(&item.agent_id)
            .copied()
            .unwrap_or(0);
        let next_state = classify_pending_capture_state(agent_obj, candidate_count);
        let prev_state = agent_obj
            .get("capture_state")
            .and_then(Value::as_str)
            .map(str::to_string);
        if prev_state.as_deref() != Some(next_state) {
            agent_obj.insert("capture_state".to_string(), serde_json::json!(next_state));
            report.changed = true;
            if next_state == "transcript_missing" {
                report.transcript_missing.push(TranscriptMissing {
                    agent_id: item.agent_id.clone(),
                    spawn_cwd: item.context.spawn_cwd.to_string_lossy().to_string(),
                    spawn_epoch: agent_obj
                        .get("spawn_epoch")
                        .and_then(Value::as_u64)
                        .unwrap_or(0),
                    expected_session_id: item
                        .context
                        .expected_session_id
                        .as_ref()
                        .map(|s| s.as_str().to_string()),
                    candidate_count,
                });
            }
        }
    }
    Ok(report)
}

/// 0.4.6 Stage 3: classify a pending agent's capture state into one of:
///   * `transcript_missing` — has had a strong trigger event AND elapsed
///     beyond grace threshold AND still no backing
///   * `pending_first_turn` — still in grace period or no trigger yet
///
/// Trigger events (CR M2): any of `first_send_at`, `last_result_at`, or a
/// recent `last_pane_output_at` indicates the worker has been interactively
/// used / done something. Without ANY trigger, we stay pending
/// even past the grace window (silent worker is not a failure to capture).
///
/// Threshold: 30 seconds from spawned_at OR 15 seconds from the first
/// trigger event, whichever is later. This avoids spurious
/// transcript_missing on slow first-paint while catching the
/// release-engineer scenario (report_result fired but no jsonl).
fn classify_pending_capture_state(
    agent_obj: &serde_json::Map<String, Value>,
    candidate_count: usize,
) -> &'static str {
    // Already-captured agents don't reach here (caller skips). We only
    // classify pending agents.
    let now = chrono::Utc::now();
    let spawned_at = agent_obj
        .get("spawned_at")
        .and_then(Value::as_str)
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&chrono::Utc));
    let elapsed_since_spawn = spawned_at
        .map(|t| now.signed_duration_since(t).num_seconds())
        .unwrap_or(0);
    // Trigger event detection — any strong signal that the worker has
    // actually been used. Pre-conditions (CR M2 in architect doc).
    let has_trigger = ["first_send_at", "last_result_at", "last_pane_output_at"]
        .iter()
        .any(|key| {
            agent_obj
                .get(*key)
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty())
        });
    // Earliest trigger timestamp for the secondary threshold.
    let earliest_trigger = ["first_send_at", "last_result_at", "last_pane_output_at"]
        .iter()
        .filter_map(|key| {
            agent_obj
                .get(*key)
                .and_then(Value::as_str)
                .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                .map(|dt| dt.with_timezone(&chrono::Utc))
        })
        .min();
    let elapsed_since_trigger = earliest_trigger
        .map(|t| now.signed_duration_since(t).num_seconds())
        .unwrap_or(0);
    const SPAWN_GRACE_SECS: i64 = 30;
    const TRIGGER_GRACE_SECS: i64 = 15;
    let past_spawn_grace = elapsed_since_spawn >= SPAWN_GRACE_SECS;
    let past_trigger_grace = has_trigger && elapsed_since_trigger >= TRIGGER_GRACE_SECS;
    let fork_pending_expired = agent_obj.get("capture_state").and_then(Value::as_str)
        == Some("pending_context_fork")
        && crate::provider::session::transition_pending_context_fork(
            has_trigger,
            past_spawn_grace && past_trigger_grace,
        )
        .is_some();
    // transcript_missing requires BOTH: a trigger occurred AND we've
    // waited past the spawn grace (so we're not blamed for slow startup).
    // candidate_count == 0 is the "no backing" signal; non-zero
    // candidates that didn't satisfy assignment go through the ambiguous
    // path above and don't reach here.
    if (fork_pending_expired || has_trigger && past_spawn_grace && past_trigger_grace)
        && candidate_count == 0
    {
        "transcript_missing"
    } else if agent_obj.get("capture_state").and_then(Value::as_str) == Some("pending_context_fork")
    {
        "pending_context_fork"
    } else {
        "pending_first_turn"
    }
}

/// ---
/// purpose: 列出「provider 本可 resume、但会话事实还不完整」的席位——即捕获通道该继续照看的那批
/// params:
///   state: 只读的 state JSON;无 agents 对象时返回空
/// returns: 按 agent id 升序的清单
/// contract:
///   provides:
///     - name: incomplete_resumable_agent_ids
///       what: 只读判定，不修改 state
/// boundary:
///   - 用全局 get_adapter 取 adapter，不接受注入——测试要替身请走 capture 通道那两个函数
///   - 不区分「从没捕获过」与「捕获过但四元组残缺」，两者都在清单里
/// ---
pub fn incomplete_resumable_agent_ids(state: &Value) -> Vec<String> {
    let Some(agents) = state.get("agents").and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut out = agents
        .iter()
        .filter_map(|(agent_id, agent)| {
            if incomplete_resumable_provider(agent, &mut crate::provider::get_adapter).is_some() {
                Some(agent_id.clone())
            } else {
                None
            }
        })
        .collect::<Vec<_>>();
    out.sort();
    out
}

/// ---
/// purpose: 会话四元组缺失时的第二条修复通道——倒序翻 event log，用该席位最近一条可信的 session.captured 记录把行补全
/// params:
///   workspace: event log 所在工作区
///   agent_id: 目标席位;事件的 agent_id 或 worker_id 命中即算该席位
///   previous: 修复前的 agent 行;provider 字段决定要不要套 claude leader-marker 过滤
///   adapter: 用于二次确认候选会话确实可 resume
///   auth_mode: 传给 session_is_resumable 的鉴权模式
///   exclude_session_ids: 调用方给出的黑名单(例如刚被判为不可用的会话)
/// returns: Some(补好四元组的新行) 表示找到可用记录;None 表示没找到，或先撞上 discard.session_tombstone 而主动放弃
/// errors: 读 event log 的 Io 错误、以及 session_is_resumable 的 ProviderError
/// contract:
///   provides:
///     - name: recover_resume_session_from_events
///       what: 修复结果一定是完整四元组;captured_at 缺事件 ts 时退到当前时间，captured_via 固定 event_log_repair
/// boundary:
///   - 只读 event log 与 rollout 路径存在性，不扫 provider 存档、不调分配器
///   - 不走分配器的 claimed-key 冲突检查，只看 exclude_session_ids 与 tombstone
///   - rollout_path 存在性用 exists()——对目录型 backing(grok)只要目录在就为真
///   - claude 家族额外过滤 leader-marker transcript;其它 provider 无等价归属过滤
///   - 修复成功会清掉 attribution_ambiguous 标记
/// ---
pub fn recover_resume_session_from_events(
    workspace: &Path,
    agent_id: &str,
    previous: &Value,
    adapter: &dyn ProviderAdapter,
    auth_mode: crate::provider::AuthMode,
    exclude_session_ids: &BTreeSet<String>,
) -> Result<Option<Value>, ProviderError> {
    // E57 postflight: read the agent's provider once; needed for the Claude
    // leader-marker filter below. Falls back to None on non-string / missing,
    // in which case the marker filter is skipped (only meaningful for Claude).
    let provider = previous
        .get("provider")
        .and_then(Value::as_str)
        .and_then(parse_provider);
    let events = crate::event_log::EventLog::new(workspace)
        .tail(0)
        .map_err(|e| ProviderError::Io(e.to_string()))?;
    let current_session = previous
        .get("session_id")
        .and_then(Value::as_str)
        .filter(|session| !session.is_empty());
    for event in events.iter().rev() {
        if !event_matches_agent(event, agent_id) {
            continue;
        }
        match event.get("event").and_then(Value::as_str) {
            Some("discard.session_tombstone") => return Ok(None),
            Some("session.captured") => {}
            _ => continue,
        }
        let Some(session_id) = event
            .get("session_id")
            .and_then(Value::as_str)
            .filter(|session| !session.is_empty())
        else {
            continue;
        };
        if current_session == Some(session_id) || exclude_session_ids.contains(session_id) {
            continue;
        }
        let Some(rollout_path) = event_rollout_path(event).filter(|path| path.exists()) else {
            continue;
        };
        // E57 postflight (lane-046-capture-gap): the capture allocator already
        // refuses Claude leader transcripts (P0 d39b5104,
        // provider/session_scan/claude.rs leader marker). Event-log
        // repair must apply the SAME filter — otherwise a stale `session.captured`
        // event from a pre-fix run (or from a window where the allocator was
        // bypassed) still pulls the 590MB leader transcript onto a worker on the
        // next restart (Mac mini repro: session_id=ea059b82 reassigned to
        // release-engineer via captured_via=event_log_repair). The check is
        // a no-op for non-Claude providers.
        if let Some(p) = provider {
            if crate::provider::session_scan::rollout_path_has_claude_leader_marker(
                p,
                &rollout_path,
            ) {
                continue;
            }
        }
        let session = SessionId::new(session_id.to_string());
        if !adapter.session_is_resumable(Some(&session), auth_mode)? {
            continue;
        }
        let mut repaired = previous.clone();
        if !repaired.is_object() {
            repaired = serde_json::json!({});
        }
        let Some(obj) = repaired.as_object_mut() else {
            continue;
        };
        // 0.4.6 tuple-atomic contract (audit §Capture 修改清单, line 113):
        // repair must yield a COMPLETE tuple. session_id + rollout_path are
        // already validated above; ensure captured_at + captured_via are
        // also always written (fall back to now() if the event has no ts).
        obj.insert("session_id".to_string(), serde_json::json!(session_id));
        obj.insert(
            "rollout_path".to_string(),
            serde_json::json!(rollout_path.to_string_lossy().to_string()),
        );
        let captured_at = event
            .get("ts")
            .and_then(Value::as_str)
            .filter(|ts| !ts.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| chrono::Utc::now().to_rfc3339());
        obj.insert("captured_at".to_string(), serde_json::json!(captured_at));
        obj.insert(
            "captured_via".to_string(),
            serde_json::json!("event_log_repair"),
        );
        if let Some(confidence) = event.get("attribution_confidence").cloned() {
            obj.insert("attribution_confidence".to_string(), confidence);
        }
        obj.remove("attribution_ambiguous");
        return Ok(Some(repaired));
    }
    Ok(None)
}

fn event_matches_agent(event: &Value, agent_id: &str) -> bool {
    ["agent_id", "worker_id"]
        .iter()
        .any(|key| event.get(*key).and_then(Value::as_str) == Some(agent_id))
}

fn event_rollout_path(event: &Value) -> Option<PathBuf> {
    event
        .get("rollout_path")
        .or_else(|| event.get("transcript_path"))
        .and_then(Value::as_str)
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
}

/// ---
/// purpose: 在「会话不完整」清单上再筛出真正被用过的席位——有 first_send_at 才算交互过
/// params:
///   state: 只读的 state JSON
/// returns: 按 agent id 升序的子集
/// contract:
///   provides:
///     - name: incomplete_interacted_resumable_agent_ids
///       what: incomplete_resumable_agent_ids 的过滤视图，只读
/// boundary:
///   - 交互判据只看 first_send_at 非空，不看 last_result_at / pane 输出
///   - 从没派过活的席位不进清单——沉默席位不算捕获失败
/// ---
pub fn incomplete_interacted_resumable_agent_ids(state: &Value) -> Vec<String> {
    interacted_session_capture(state).1
}

pub(crate) fn interacted_session_capture(state: &Value) -> (usize, Vec<String>) {
    let mut checked = 0;
    let mut incomplete = Vec::new();
    if let Some(agents) = state.get("agents").and_then(Value::as_object) {
        for (id, agent) in agents {
            if agent.get("first_send_at").and_then(Value::as_str).is_some_and(|v| !v.is_empty())
                && resumable_capture_provider(agent, &mut crate::provider::get_adapter, false).is_some()
            {
                checked += 1;
                if !agent_session_complete(agent) {
                    incomplete.push(id.clone());
                }
            }
        }
    }
    incomplete.sort();
    (checked, incomplete)
}

struct PendingSessionCapture {
    agent_id: String,
    provider: Provider,
    team_key: String,
    context: CaptureSessionContext,
}

fn pending_session_capture_with_policy<F>(
    agent_id: &str,
    agent: &Value,
    adapter_for: &mut F,
    allow_stopped: bool,
) -> Option<PendingSessionCapture>
where
    F: FnMut(Provider) -> Box<dyn ProviderAdapter>,
{
    if agent.get("capture_state").and_then(Value::as_str) == Some("attribution_ambiguous") {
        return None;
    }
    let provider = incomplete_resumable_provider_with_policy(agent, adapter_for, allow_stopped)?;
    let spawn_cwd = agent
        .get("spawn_cwd")
        .and_then(Value::as_str)
        .filter(|cwd| !cwd.is_empty())?;
    // New cohorts carry a boundary and are filtered fail-closed by the
    // canonical scanner. Legacy rows may predate spawned_at; keep their
    // boundary absent so they can still use the allocator's identity,
    // collision, and unique-candidate guards instead of being skipped.
    let spawned_at = agent
        .get("spawned_at")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let expected_session_id = agent
        .get("_pending_session_id")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(SessionId::new);
    if matches!(provider, Provider::Codex)
        && agent.get("capture_state").and_then(Value::as_str) == Some("pending_context_fork")
        && expected_session_id.is_none()
    {
        return None;
    }
    Some(PendingSessionCapture {
        agent_id: agent_id.to_string(),
        provider,
        team_key: agent
            .get("owner_team_id")
            .or_else(|| agent.get("team_key"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("current")
            .to_string(),
        context: CaptureSessionContext {
            agent_id: agent_id.to_string(),
            spawn_cwd: PathBuf::from(spawn_cwd),
            pane_id: agent
                .get("pane_id")
                .and_then(Value::as_str)
                .filter(|pane| !pane.is_empty())
                .map(str::to_string),
            pane_pid: agent
                .get("pane_pid")
                .and_then(Value::as_u64)
                .and_then(|pid| u32::try_from(pid).ok()),
            spawned_at,
            expected_session_id,
            provider_projects_root: agent
                .get("claude_projects_root")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from),
        },
    })
}

fn incomplete_resumable_provider<F>(agent: &Value, adapter_for: &mut F) -> Option<Provider>
where
    F: FnMut(Provider) -> Box<dyn ProviderAdapter>,
{
    incomplete_resumable_provider_with_policy(agent, adapter_for, false)
}

fn incomplete_resumable_provider_with_policy<F>(
    agent: &Value,
    adapter_for: &mut F,
    allow_stopped: bool,
) -> Option<Provider>
where
    F: FnMut(Provider) -> Box<dyn ProviderAdapter>,
{
    if agent_session_complete(agent) {
        return None;
    }
    resumable_capture_provider(agent, adapter_for, allow_stopped)
}

fn resumable_capture_provider<F>(agent: &Value, adapter_for: &mut F, allow_stopped: bool) -> Option<Provider>
where
    F: FnMut(Provider) -> Box<dyn ProviderAdapter>,
{
    if !allow_stopped
        && (crate::state::projection::agent_explicit_stop(agent)
            || agent
                .get("status")
                .and_then(Value::as_str)
                .is_some_and(|status| status != "running"))
    {
        return None;
    }
    let provider = agent
        .get("provider")
        .and_then(Value::as_str)
        .and_then(parse_provider)?;
    agent
        .get("spawn_cwd")
        .and_then(Value::as_str)
        .filter(|cwd| !cwd.is_empty())?;
    if !adapter_for(provider).caps().resume {
        return None;
    }
    Some(provider)
}

#[cfg(test)]
mod stopped_capture_tests {
    use super::*;

    #[test]
    fn capture_delta_keeps_history_and_stopped_state_without_promoting_pending_ids() {
        let mut row = serde_json::json!({"provider":"claude_code","status":"stopped","explicit_stop":true,
            "_pending_session_id":"pending","session_history":[{"session_id":"ancestor"}]});
        let pending = row.clone();
        assert!(same_capture_incarnation(&row, &pending));
        assert!(row["session_id"].is_null());
        let captured = serde_json::json!({"session_id":"pending","rollout_path":"/verified/transcript",
            "captured_at":"now","captured_via":"fixture","capture_state":"captured"});
        apply_capture_delta(&mut row, &captured);
        assert_eq!(row["session_id"], "pending");
        assert!(row.get("_pending_session_id").is_none());
        assert_eq!(row["status"], "stopped");
        assert_eq!(row["explicit_stop"], true);
        assert_eq!(row["session_history"], pending["session_history"]);
    }

    #[test]
    fn delivery_capture_fences_replaced_incarnations_and_allows_same_seat_stop() {
        let expected = serde_json::json!({"provider":"pi","pane_pid":123,"pane_id":"%8",
            "spawned_at":"one","status":"running","session_id":null});
        let mut stopped = expected.clone();
        stopped["status"] = serde_json::json!("stopped");
        stopped["explicit_stop"] = serde_json::json!(true);
        assert!(same_capture_incarnation(&stopped, &expected));
        for (key, value) in [
            ("provider", serde_json::json!("claude_code")),
            ("pane_pid", serde_json::json!(456)),
            ("spawned_at", serde_json::json!("two")),
            ("contract_instance", serde_json::json!("native-next")),
        ] {
            let mut replaced = stopped.clone();
            replaced[key] = value;
            assert!(!same_capture_incarnation(&replaced, &expected), "{key}");
        }
        assert!(!same_capture_incarnation(&Value::Null, &expected));
    }

    #[test]
    fn explicit_stop_is_checked_before_adapter_or_backing_probes() {
        let calls = std::cell::Cell::new(0);
        let mut lookup = |provider| {
            calls.set(calls.get() + 1);
            crate::provider::get_adapter(provider)
        };
        for row in [
            serde_json::json!({"status":"stopped","provider":"pi","spawn_cwd":"/controlled"}),
            serde_json::json!({"status":"running","explicit_stop":true,"provider":"pi","spawn_cwd":"/controlled"}),
            serde_json::json!({"status":"running","explicit_stop":"false","provider":"pi","spawn_cwd":"/controlled"}),
        ] {
            assert!(incomplete_resumable_provider(&row, &mut lookup).is_none());
            assert_eq!(calls.get(), 0, "held seat reached adapter lookup");
        }
        let _ = incomplete_resumable_provider(
            &serde_json::json!({"status":"running","explicit_stop":false,"provider":"pi","spawn_cwd":"/controlled"}),
            &mut lookup,
        );
        assert_eq!(
            calls.get(), 1,
            "active control must still be eligible for capture"
        );
    }
}

fn agent_session_complete(agent: &Value) -> bool {
    // RM-039-SESS-001 step 1 (architect verdict 2026-06-22): historically
    // this returned true the moment `rollout_path` was non-empty — even when
    // the file no longer existed on disk. That created a "stale-positive"
    // capture tuple: the worker had a session_id + a stored rollout_path,
    // but the provider had rotated/garbage-collected the actual transcript
    // file. `pending_session_capture` skipped agents whose
    // `agent_session_complete()` was true, so the runtime never recaptured
    // the now-broken backing, and downstream consumers saw the stale tuple
    // as authoritative.
    //
    // Fix: a non-empty `rollout_path` only counts as complete when the path
    // actually exists. session_id remains a required non-empty check
    // (architect directive: "Keep session_id non-empty as required; do not
    // infer context from event log alone unless the referenced transcript
    // path exists.").
    //
    // Blocker-2 Layer-1 (prerelease 0.4.0, architect bugs-prerelease-blockers.md §139):
    // existence alone is not enough — a small Claude session-metadata JSON
    // (~/.claude/sessions/<pid>.json, ~300-400 bytes, sessionId only, no
    // assistant/user records) used to satisfy this and prevent recapture of
    // the real .claude/projects/<cwd>/<sid>.jsonl transcript. For
    // Claude/ClaudeCode rollout paths, additionally require a recognizable
    // transcript lifecycle record (an assistant or user record). Other
    // providers keep existence-only semantics (codex 不可改项).
    let session_id_ok = agent
        .get("session_id")
        .and_then(Value::as_str)
        .is_some_and(|session| !session.is_empty());
    if !session_id_ok {
        return false;
    }
    // S1-CAPTURE-001 (0.4.8, CR M3 provider-agnostic): pending mismatch guard.
    // When fresh-start has written a new `_pending_session_id` but the old
    // authoritative `session_id` is still present and differs, the tuple is
    // STALE — the new process has a different session that has not been
    // captured yet. Returning true here would let capture skip this agent
    // and keep treating the old transcript as authoritative (the gate's
    // observed mis-attribution). Force re-capture by reporting incomplete.
    // The fresh-tuple clear in mark_agent_started (lifecycle/restart/agent.rs)
    // is the primary fix; this guard handles historical poison state where
    // both fields already coexist from a prior version.
    let pending = agent
        .get("_pending_session_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let current = agent
        .get("session_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    if let (Some(pending), Some(current)) = (pending, current) {
        if pending != current {
            return false;
        }
    }
    let rollout_path = match agent
        .get("rollout_path")
        .and_then(Value::as_str)
        .filter(|path| !path.is_empty())
    {
        Some(path) => path,
        None => return false,
    };
    // 0.4.6 tuple-atomic contract (audit §Capture 修改清单, line 110):
    // a "complete" agent session requires the FULL authoritative tuple —
    // session_id + rollout_path + captured_at + captured_via. Without these
    // last two, a row is a partial tuple and capture must re-run.
    let captured_at_ok = agent
        .get("captured_at")
        .and_then(Value::as_str)
        .is_some_and(|ts| !ts.is_empty());
    let captured_via_ok = agent
        .get("captured_via")
        .and_then(Value::as_str)
        .is_some_and(|via| !via.is_empty());
    if !captured_at_ok || !captured_via_ok {
        return false;
    }
    let path = std::path::Path::new(rollout_path);
    if !path.exists() {
        return false;
    }
    let provider_wire = agent.get("provider").and_then(Value::as_str).unwrap_or("");
    #[cfg(unix)]
    if crate::pi_rpc::selected(agent) {
        return current.is_some_and(|id| rpc_backing(agent, path, &SessionId::new(id)));
    }
    if parse_provider(provider_wire).is_some_and(is_claude_family) {
        return claude_rollout_has_lifecycle_records(path);
    }
    true
}

/// Blocker-2 Layer-1 (prerelease 0.4.0): a Claude rollout file qualifies as
/// activity backing only when it contains at least one recognizable transcript
/// lifecycle record (top-level `type:"assistant"` or `type:"user"`). The
/// ~/.claude/sessions/<pid>.json metadata file has neither, so this returns
/// false for it and the runtime recaptures via the .claude/projects/<cwd>/
/// scan in adapter.rs. Bounded read so a large transcript is not slurped.
fn claude_rollout_has_lifecycle_records(path: &std::path::Path) -> bool {
    use std::io::Read;
    const MAX_BYTES: u64 = 65_536;
    let Ok(file) = std::fs::File::open(path) else {
        return false;
    };
    let mut bytes = Vec::new();
    if file.take(MAX_BYTES).read_to_end(&mut bytes).is_err() {
        return false;
    }
    let text = String::from_utf8_lossy(&bytes);
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed) else {
            continue;
        };
        let kind = value.get("type").and_then(Value::as_str).unwrap_or("");
        if matches!(kind, "assistant" | "user") {
            return true;
        }
    }
    false
}

fn allocate_session_candidates(
    pending: &[PendingSessionCapture],
    candidates_by_agent: &BTreeMap<String, Vec<CapturedSessionCandidate>>,
    claimed: &mut BTreeSet<String>,
) -> (BTreeMap<String, CapturedSessionCandidate>, BTreeSet<String>) {
    let mut assignments = BTreeMap::new();
    let mut ambiguous = BTreeSet::new();

    // Stage 1 amendment (architect direction 2026-06-23, S1-CAPTURE-002 fix):
    // ExpectedSessionId pre-pass. For each pending agent that carries an
    // `_pending_session_id`, the strongest possible binding is the candidate
    // whose `session_id` exactly matches that expected id. Run this BEFORE
    // the existing PositiveAgentId / PathAgentId / global one-to-one passes,
    // because the global one-to-one pass uses
    // `remaining_agents.zip(candidates.into_values())` (BTreeMap sorted by
    // candidate-key, not by agent ownership) and can produce CROSS
    // assignments (claude-a → claude-b's transcript and vice versa) when two
    // pending agents both have expected ids but no PositiveAgentId/PathAgentId
    // hint — those would be rejected by the mismatch guard at apply time,
    // leaving both agents `attribution_ambiguous` instead of correctly
    // bound. With this pre-pass the global one-to-one only ever sees agents
    // that have NO expected id (or whose expected candidate is unavailable
    // / collides), and the cross-assignment hazard is eliminated.
    for item in pending {
        let Some(expected) = item.context.expected_session_id.as_ref() else {
            continue;
        };
        let Some(agent_candidates) = candidates_by_agent.get(&item.agent_id) else {
            continue;
        };
        let exact_matches: Vec<&CapturedSessionCandidate> = agent_candidates
            .iter()
            .filter(|candidate| {
                candidate
                    .captured
                    .session_id
                    .as_ref()
                    .is_some_and(|sid| sid.as_str() == expected.as_str())
            })
            .filter(|candidate| !candidate_keys_collide(item, candidate, claimed))
            .collect();
        // Uniqueness requirement: only assign when the expected id maps to
        // exactly one available candidate. Multiple matches or a colliding
        // single match leave the agent for the ambiguity path below.
        if exact_matches.len() == 1 {
            let candidate = exact_matches[0].clone();
            claimed.extend(captured_provider_session_keys(item, &candidate.captured));
            assignments.insert(item.agent_id.clone(), candidate);
        }
    }

    for item in pending {
        if assignments.contains_key(&item.agent_id) {
            continue;
        }
        if let Some(candidate) = unique_available_candidate(
            candidates_by_agent.get(&item.agent_id),
            claimed,
            CandidateMatchKind::PositiveAgentId,
            item,
        ) {
            claimed.extend(captured_provider_session_keys(item, &candidate.captured));
            assignments.insert(item.agent_id.clone(), candidate);
        }
    }
    for item in pending {
        if assignments.contains_key(&item.agent_id) {
            continue;
        }
        if let Some(candidate) = unique_available_candidate(
            candidates_by_agent.get(&item.agent_id),
            claimed,
            CandidateMatchKind::PathAgentId,
            item,
        ) {
            claimed.extend(captured_provider_session_keys(item, &candidate.captured));
            assignments.insert(item.agent_id.clone(), candidate);
        }
    }
    allocate_global_one_to_one(pending, candidates_by_agent, claimed, &mut assignments);
    for item in pending {
        if assignments.contains_key(&item.agent_id) {
            continue;
        }
        // P0 (lane-046-capture-gap): Claude without a framework expected
        // session id must not accept the weak `Any` fallback.
        if provider_no_expected_requires_positive_attribution(item) {
            if candidates_by_agent
                .get(&item.agent_id)
                .is_some_and(|candidates| !candidates.is_empty())
            {
                ambiguous.insert(item.agent_id.clone());
            }
            continue;
        }
        // 0.5.x Codex cross-bind: a single provider-specific candidate may be
        // captured when it has no conflicting embedded identity, but a same-cwd
        // multi-candidate set must remain ambiguous instead of using weak
        // sorted zip / Any attribution.
        if codex_no_expected(item)
            && candidates_by_agent
                .get(&item.agent_id)
                .is_some_and(|candidates| candidates.len() > 1)
        {
            ambiguous.insert(item.agent_id.clone());
            continue;
        }
        match unique_available_candidate(
            candidates_by_agent.get(&item.agent_id),
            claimed,
            CandidateMatchKind::Any,
            item,
        ) {
            Some(candidate)
                if codex_no_expected(item)
                    && candidate_is_visible_to_pending_peer(
                        item,
                        &candidate,
                        pending,
                        candidates_by_agent,
                    ) =>
            {
                ambiguous.insert(item.agent_id.clone());
            }
            Some(candidate) => {
                claimed.extend(captured_provider_session_keys(item, &candidate.captured));
                assignments.insert(item.agent_id.clone(), candidate);
            }
            None => {
                if candidates_by_agent
                    .get(&item.agent_id)
                    .is_some_and(|candidates| !candidates.is_empty())
                {
                    ambiguous.insert(item.agent_id.clone());
                }
            }
        }
    }
    (assignments, ambiguous)
}

fn candidate_is_visible_to_pending_peer(
    owner: &PendingSessionCapture,
    candidate: &CapturedSessionCandidate,
    pending: &[PendingSessionCapture],
    candidates_by_agent: &BTreeMap<String, Vec<CapturedSessionCandidate>>,
) -> bool {
    let owner_keys = captured_provider_session_keys(owner, &candidate.captured);
    pending.iter().any(|peer| {
        peer.agent_id != owner.agent_id
            && peer.provider == owner.provider
            && peer.team_key == owner.team_key
            && candidates_by_agent
                .get(&peer.agent_id)
                .is_some_and(|candidates| {
                    candidates.iter().any(|peer_candidate| {
                        !owner_keys.is_disjoint(&captured_provider_session_keys(
                            peer,
                            &peer_candidate.captured,
                        ))
                    })
                })
    })
}

fn allocate_global_one_to_one(
    pending: &[PendingSessionCapture],
    candidates_by_agent: &BTreeMap<String, Vec<CapturedSessionCandidate>>,
    claimed: &mut BTreeSet<String>,
    assignments: &mut BTreeMap<String, CapturedSessionCandidate>,
) {
    // P0 (lane-046-capture-gap + 0.5.x Codex cross-bind): exclude
    // no-expected agents from the global one-to-one weak allocator. They must
    // use PositiveAgentId, PathAgentId, or the per-agent unique-candidate path
    // only.
    let remaining_agents = pending
        .iter()
        .filter(|item| !assignments.contains_key(&item.agent_id))
        .filter(|item| !provider_no_expected_disables_global_one_to_one(item))
        .map(|item| item.agent_id.clone())
        .collect::<Vec<_>>();
    if remaining_agents.is_empty() {
        return;
    }
    let mut candidates = BTreeMap::new();
    for agent_id in &remaining_agents {
        let Some(agent_candidates) = candidates_by_agent.get(agent_id) else {
            return;
        };
        let Some(owner) = pending.iter().find(|item| item.agent_id == *agent_id) else {
            continue;
        };
        for candidate in agent_candidates {
            if candidate_keys_collide(owner, candidate, claimed) {
                continue;
            }
            let key = candidate_key(owner, candidate);
            if key.is_empty() {
                continue;
            }
            candidates.entry(key).or_insert_with(|| candidate.clone());
        }
    }
    if candidates.len() != remaining_agents.len() {
        return;
    }
    for (agent_id, candidate) in remaining_agents.into_iter().zip(candidates.into_values()) {
        if let Some(item) = pending.iter().find(|item| item.agent_id == agent_id) {
            claimed.extend(captured_provider_session_keys(item, &candidate.captured));
        }
        assignments.insert(agent_id, candidate);
    }
}

fn provider_no_expected_requires_positive_attribution(item: &PendingSessionCapture) -> bool {
    matches!(item.provider, Provider::Claude | Provider::ClaudeCode)
        && item.context.expected_session_id.is_none()
}

fn provider_no_expected_disables_global_one_to_one(item: &PendingSessionCapture) -> bool {
    matches!(
        item.provider,
        Provider::Codex | Provider::Claude | Provider::ClaudeCode
    ) && item.context.expected_session_id.is_none()
}

fn codex_no_expected(item: &PendingSessionCapture) -> bool {
    matches!(item.provider, Provider::Codex) && item.context.expected_session_id.is_none()
}

fn unique_available_candidate(
    candidates: Option<&Vec<CapturedSessionCandidate>>,
    claimed: &BTreeSet<String>,
    match_kind: CandidateMatchKind,
    owner: &PendingSessionCapture,
) -> Option<CapturedSessionCandidate> {
    let matches = candidates?
        .iter()
        .filter(|candidate| match match_kind {
            CandidateMatchKind::PositiveAgentId => candidate.positive_agent_id_match,
            CandidateMatchKind::PathAgentId => candidate.agent_path_match,
            CandidateMatchKind::Any => true,
        })
        .filter(|candidate| !candidate_keys_collide(owner, candidate, claimed))
        .cloned()
        .collect::<Vec<_>>();
    if matches.len() == 1 {
        matches.into_iter().next()
    } else {
        None
    }
}

#[derive(Clone, Copy)]
enum CandidateMatchKind {
    PositiveAgentId,
    PathAgentId,
    Any,
}

fn candidate_keys_collide(
    owner: &PendingSessionCapture,
    candidate: &CapturedSessionCandidate,
    claimed: &BTreeSet<String>,
) -> bool {
    captured_provider_session_keys(owner, &candidate.captured)
        .iter()
        .any(|key| claimed.contains(key))
}

fn candidate_key(owner: &PendingSessionCapture, candidate: &CapturedSessionCandidate) -> String {
    captured_provider_session_keys(owner, &candidate.captured)
        .into_iter()
        .collect::<Vec<_>>()
        .join("|")
}

/// 0.4.6 tuple-atomic contract (audit §Capture 修改清单, line 111): writes
/// the authoritative session tuple if and only if the candidate carries
/// BOTH `session_id` and `rollout_path`. A partial candidate (e.g.
/// scanner returned ambiguous attribution with no session_id) MUST NOT
/// stamp `captured_at` / `captured_via` onto the row, because that
/// produces a partial tuple that downstream readers treat as authority.
/// Returns true iff the full tuple was written.
fn apply_captured_session(
    agent_obj: &mut serde_json::Map<String, Value>,
    captured: &CapturedSession,
) -> bool {
    let Some(session_id) = captured.session_id.as_ref() else {
        return false;
    };
    let Some(rollout_path) = captured.rollout_path.as_ref() else {
        return false;
    };
    agent_obj.insert(
        "session_id".to_string(),
        serde_json::json!(session_id.as_str()),
    );
    agent_obj.insert(
        "rollout_path".to_string(),
        serde_json::json!(rollout_path.as_path().to_string_lossy()),
    );
    agent_obj.insert(
        "captured_at".to_string(),
        serde_json::json!(chrono::Utc::now().to_rfc3339()),
    );
    agent_obj.insert(
        "captured_via".to_string(),
        serde_json::to_value(captured.captured_via).unwrap_or(Value::Null),
    );
    agent_obj.insert(
        "attribution_confidence".to_string(),
        serde_json::to_value(captured.attribution_confidence).unwrap_or(Value::Null),
    );
    agent_obj.remove("attribution_ambiguous");
    // S1-CAPTURE-001 (0.4.8): after writing the authoritative tuple, the
    // `_pending_session_id` placeholder is no longer needed — remove it so
    // future reads don't trip the pending-mismatch guard in
    // agent_session_complete. Also stamp capture_state="captured" for
    // diagnose/status observability.
    agent_obj.remove("_pending_session_id");
    agent_obj.insert("capture_state".to_string(), serde_json::json!("captured"));
    true
}

fn claimed_provider_session_keys(
    state: &Value,
    agents: &serde_json::Map<String, Value>,
    pending_ids: &BTreeSet<String>,
) -> BTreeSet<String> {
    let mut keys = BTreeSet::new();
    let team_key = crate::state::projection::team_state_key(state);
    // 1. Every other already-known worker session. The pending row itself is
    // excluded so an incomplete tuple can still be repaired in place.
    for (agent_id, agent) in agents {
        if pending_ids.contains(agent_id) {
            continue;
        }
        push_provider_session_keys(&mut keys, &team_key, agent_id, agent);
    }
    if let Some(teams) = state.get("teams").and_then(Value::as_object) {
        for (nested_team_key, team_state) in teams {
            if let Some(nested_agents) = team_state.get("agents").and_then(Value::as_object) {
                for (agent_id, agent) in nested_agents {
                    if nested_team_key == &team_key && pending_ids.contains(agent_id) {
                        continue;
                    }
                    push_provider_session_keys(&mut keys, nested_team_key, agent_id, agent);
                }
            }
        }
    }
    // 2. P0 (lane-046-capture-gap): leader anchor sessions. The leader's
    //    own provider transcript must never be attributed to a worker. Scan
    //    state.leader_receiver, state.team_owner, and the same fields under
    //    state.teams.<key>. Cover all known provider session field names so
    //    a present transcript path/id excludes that session from worker
    //    allocation.
    push_leader_provider_session_keys(&mut keys, state);
    if let Some(teams) = state.get("teams").and_then(Value::as_object) {
        for team_state in teams.values() {
            push_leader_provider_session_keys(&mut keys, team_state);
        }
    }
    keys
}

fn push_provider_session_keys(
    keys: &mut BTreeSet<String>,
    fallback_team_key: &str,
    fallback_agent_id: &str,
    value: &Value,
) {
    let provider = value
        .get("provider")
        .and_then(Value::as_str)
        .and_then(parse_provider)
        .unwrap_or(Provider::Fake);
    let team_key = value
        .get("owner_team_id")
        .or_else(|| value.get("team_key"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback_team_key);
    let agent_id = value
        .get("agent_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback_agent_id);
    for field in ["session_id", "provider_session_id"] {
        if let Some(session_id) = value
            .get(field)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            if let Some(key) = SessionAttributionKey::new(provider, team_key, agent_id, session_id)
            {
                keys.insert(session_attribution_key_string(&key));
            }
            keys.insert(global_session_attribution_key_string(session_id));
        }
    }
    // Copilot stores every session in one shared session-store.db. Session id
    // is the attribution identity; treating the shared DB path as globally
    // exclusive makes an exact expected id collide with every sibling.
    if matches!(provider, Provider::Copilot) {
        return;
    }
    for field in ["rollout_path", "transcript_path"] {
        if let Some(path) = value
            .get(field)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            keys.insert(transcript_attribution_key_string(
                provider, team_key, agent_id, path,
            ));
            keys.insert(global_transcript_attribution_key_string(path));
        }
    }
}

fn push_leader_provider_session_keys(keys: &mut BTreeSet<String>, scope: &Value) {
    for anchor in ["leader_receiver", "team_owner"] {
        if let Some(node) = scope.get(anchor) {
            push_provider_session_keys(keys, "leader", "leader", node);
        }
    }
}

fn captured_provider_session_keys(
    owner: &PendingSessionCapture,
    captured: &CapturedSession,
) -> BTreeSet<String> {
    let mut keys = BTreeSet::new();
    let team_key = owner.team_key.as_str();
    if let Some(session_id) = &captured.session_id {
        if let Some(key) = SessionAttributionKey::new(
            owner.provider,
            team_key,
            owner.agent_id.as_str(),
            session_id.as_str(),
        ) {
            keys.insert(session_attribution_key_string(&key));
        }
        keys.insert(global_session_attribution_key_string(session_id.as_str()));
    }
    if !matches!(owner.provider, Provider::Copilot) {
        if let Some(rollout_path) = &captured.rollout_path {
            let path = rollout_path.as_path().to_string_lossy();
            keys.insert(transcript_attribution_key_string(
                owner.provider,
                team_key,
                owner.agent_id.as_str(),
                &path,
            ));
            keys.insert(global_transcript_attribution_key_string(&path));
        }
    }
    keys
}

fn session_attribution_key_string(key: &SessionAttributionKey) -> String {
    format!(
        "SessionAttributionKey(provider={:?},team={},agent={},session={})",
        key.provider(),
        key.team_key(),
        key.agent_id(),
        key.session_id()
    )
}

fn transcript_attribution_key_string(
    provider: Provider,
    team_key: &str,
    agent_id: &str,
    path: &str,
) -> String {
    format!("TranscriptAttributionKey(provider={provider:?},team={team_key},agent={agent_id},path={path})")
}

fn global_session_attribution_key_string(session_id: &str) -> String {
    format!("GlobalSessionAttributionKey(session={session_id})")
}

fn global_transcript_attribution_key_string(path: &str) -> String {
    format!("GlobalTranscriptAttributionKey(path={path})")
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use std::sync::Arc;

    #[derive(Clone)]
    pub(crate) struct CaptureCandidatesAdapter {
        provider: Provider,
        fail_agent_id: Option<String>,
        error: String,
        /// Stage 1 amendment test support (architect direction 2026-06-23):
        /// per-agent candidate map. When set, the adapter returns the mapped
        /// candidates for `context.agent_id` instead of an empty list. Lets
        /// the allocator-level test inject expected-id candidates for two
        /// pending agents and observe cross-assignment regressions.
        candidates_by_agent: Option<Arc<BTreeMap<String, Vec<CapturedSessionCandidate>>>>,
    }

    impl CaptureCandidatesAdapter {
        /// ---
        /// purpose: 造一个可控的测试替身 adapter:指定 provider，并可让某个席位的候选扫描必定失败
        /// params:
        ///   provider: 替身自称的 provider
        ///   fail_agent_id: 该席位的 capture_session_candidates 返回错误;None 表示都不失败
        ///   error: 失败时携带的错误文本
        /// returns: 未挂候选表的替身;候选表另经 with_candidates 注入
        /// contract:
        ///   provides:
        ///     - name: new
        ///       what: 纯构造，无 I/O
        /// boundary:
        ///   - 仅 cfg(test) 存在，不进产品二进制
        /// ---
        pub(crate) fn new(provider: Provider, fail_agent_id: Option<&str>, error: &str) -> Self {
            Self {
                provider,
                fail_agent_id: fail_agent_id.map(str::to_string),
                error: error.to_string(),
                candidates_by_agent: None,
            }
        }

        /// ---
        /// purpose: 给测试替身挂一张 agent_id → 候选列表的表，用来构造分配器层面的交叉归属回归
        /// params:
        ///   candidates_by_agent: 按席位 id 索引的候选;未列入的席位仍返回空列表
        /// returns: 挂好表的自身(builder 风格，消费 self)
        /// contract:
        ///   provides:
        ///     - name: with_candidates
        ///       what: 只改替身内部状态，不触发任何扫描
        /// boundary:
        ///   - 仅 cfg(test) 存在，不进产品二进制
        /// ---
        pub(crate) fn with_candidates(
            mut self,
            candidates_by_agent: BTreeMap<String, Vec<CapturedSessionCandidate>>,
        ) -> Self {
            self.candidates_by_agent = Some(Arc::new(candidates_by_agent));
            self
        }
    }

    impl ProviderAdapter for CaptureCandidatesAdapter {
        fn provider(&self) -> Provider {
            self.provider
        }

        fn caps(&self) -> crate::provider::ProviderCaps {
            crate::provider::ProviderCaps {
                resume: true,
                fork: false,
                native_mcp_config: false,
                writes_global_settings: false,
            }
        }

        fn is_installed(&self) -> bool {
            true
        }




        fn build_command_with_permissions(
            &self,
            _auth_mode: crate::provider::AuthMode,
            _mcp_config: Option<&crate::provider::McpConfig>,
            _system_prompt: Option<&str>,
            _model: Option<&str>,
            _dangerously_skip_permissions: bool,
        ) -> Result<Vec<String>, ProviderError> {
            Err(ProviderError::CapabilityUnsupported(
                "test adapter".to_string(),
            ))
        }

        fn capture_session_id(
            &self,
            _agent_id: &str,
            _spawn_cwd: &std::path::Path,
            _timeout_s: u64,
        ) -> Result<Option<CapturedSession>, ProviderError> {
            Err(ProviderError::CapabilityUnsupported(
                "test adapter".to_string(),
            ))
        }

        fn capture_session_candidates(
            &self,
            context: &CaptureSessionContext,
            _timeout_s: u64,
        ) -> Result<Vec<CapturedSessionCandidate>, ProviderError> {
            if self.fail_agent_id.as_deref() == Some(context.agent_id.as_str()) {
                return Err(ProviderError::Io(self.error.clone()));
            }
            if let Some(map) = self.candidates_by_agent.as_ref() {
                if let Some(candidates) = map.get(&context.agent_id) {
                    return Ok(candidates.clone());
                }
            }
            Ok(Vec::new())
        }


        fn session_is_resumable(
            &self,
            _session_id: Option<&SessionId>,
            _auth_mode: crate::provider::AuthMode,
        ) -> Result<bool, ProviderError> {
            Ok(true)
        }


        fn build_resume_command_with_context(
            &self,
            _session_id: Option<&SessionId>,
            _auth_mode: crate::provider::AuthMode,
            _mcp_config: Option<&crate::provider::McpConfig>,
            _system_prompt: Option<&str>,
            _model: Option<&str>,
            _dangerously_skip_permissions: bool,
        ) -> Result<Vec<String>, ProviderError> {
            Err(ProviderError::CapabilityUnsupported(
                "test adapter".to_string(),
            ))
        }


        fn fork_with_context(
            &self,
            _session_id: Option<&SessionId>,
            _auth_mode: crate::provider::AuthMode,
            _mcp_config: Option<&crate::provider::McpConfig>,
            _system_prompt: Option<&str>,
            _model: Option<&str>,
            _dangerously_skip_permissions: bool,
        ) -> Result<Vec<String>, ProviderError> {
            Err(ProviderError::CapabilityUnsupported(
                "test adapter".to_string(),
            ))
        }

        fn mcp_config(
            &self,
            _auth_mode: crate::provider::AuthMode,
        ) -> Result<crate::provider::McpConfig, ProviderError> {
            Err(ProviderError::CapabilityUnsupported(
                "test adapter".to_string(),
            ))
        }



    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod u1_tests {
    use super::*;

    use crate::provider::{CaptureVia, CapturedSession, Confidence, RolloutPath, SessionId};
    use std::path::PathBuf;

    fn leader_like_candidate(session_id: &str, path: &str) -> CapturedSessionCandidate {
        CapturedSessionCandidate {
            captured: CapturedSession {
                session_id: Some(SessionId::new(session_id)),
                rollout_path: Some(RolloutPath::new(PathBuf::from(path))),
                captured_via: CaptureVia::FsWatch,
                attribution_confidence: Confidence::High,
                spawn_cwd: PathBuf::from("/tmp/u1-cwd"),
            },
            embedded_agent_id: None,
            positive_agent_id_match: false,
            agent_path_match: false,
        }
    }

    fn worker_owned_candidate(session_id: &str, path: &str) -> CapturedSessionCandidate {
        CapturedSessionCandidate {
            captured: CapturedSession {
                session_id: Some(SessionId::new(session_id)),
                rollout_path: Some(RolloutPath::new(PathBuf::from(path))),
                captured_via: CaptureVia::FsWatch,
                attribution_confidence: Confidence::High,
                spawn_cwd: PathBuf::from("/tmp/u1-cwd"),
            },
            embedded_agent_id: None,
            positive_agent_id_match: true,
            agent_path_match: false,
        }
    }

    /// P0 RED-1 (lane-046-capture-gap): a Claude worker with
    /// expected_session_id=None must NOT capture a candidate that has neither
    /// positive_agent_id_match nor agent_path_match — even when it is the
    /// only candidate (the leader-transcript-as-only-candidate failure mode
    /// from the macmini repro). Must end up ambiguous, not assigned.
    #[test]
    fn claude_no_expected_single_leader_candidate_is_not_assigned() {
        let mut state = serde_json::json!({
            "agents": {
                "release_engineer": {
                    "provider": "claude",
                    "status": "running",
                    "spawn_cwd": "/tmp/u1-cwd"
                }
            }
        });
        let mut canned = BTreeMap::new();
        canned.insert(
            "release_engineer".to_string(),
            vec![leader_like_candidate(
                "ea059b82-c53e-4654-9590-9f3e6d46f0ca",
                "/Users/runner/.claude/projects/-Users-runner-team/ea059b82.jsonl",
            )],
        );
        let canned_for_adapter = canned.clone();
        let mut adapter_for = move |provider| {
            Box::new(
                test_support::CaptureCandidatesAdapter::new(provider, None, "")
                    .with_candidates(canned_for_adapter.clone()),
            ) as Box<dyn ProviderAdapter>
        };
        let report = capture_missing_provider_sessions_once(&mut state, &mut adapter_for, true, 0)
            .expect("capture pass succeeds");
        assert!(
            report.assigned.is_empty(),
            "Claude no-expected + weak (no positive/path) candidate must NOT be assigned; got {:?}",
            report.assigned
        );
        let agent = state
            .get("agents")
            .and_then(|a| a.get("release_engineer"))
            .expect("agent present");
        assert!(
            agent.get("session_id").is_none(),
            "agent.session_id must remain empty when capture is refused; got {agent:?}"
        );
    }

    #[test]
    fn codex_no_expected_same_cwd_candidates_without_identity_do_not_global_zip_assign() {
        let mut state = serde_json::json!({
            "agents": {
                "frontend": {
                    "provider": "codex",
                    "status": "running",
                    "spawn_cwd": "/tmp/u1-cwd"
                },
                "ios-dev": {
                    "provider": "codex",
                    "status": "running",
                    "spawn_cwd": "/tmp/u1-cwd"
                }
            }
        });
        let candidates = vec![
            leader_like_candidate(
                "019f3327-c35a-7023-b3cd-1bea93a7a157",
                "/Users/runner/.codex/sessions/2026/07/06/rollout-frontend-poison.jsonl",
            ),
            leader_like_candidate(
                "019f3327-d6d7-7c80-846a-0db4821714fb",
                "/Users/runner/.codex/sessions/2026/07/06/rollout-ios-poison.jsonl",
            ),
        ];
        let mut canned = BTreeMap::new();
        canned.insert("frontend".to_string(), candidates.clone());
        canned.insert("ios-dev".to_string(), candidates);
        let canned_for_adapter = canned.clone();
        let mut adapter_for = move |provider| {
            Box::new(
                test_support::CaptureCandidatesAdapter::new(provider, None, "")
                    .with_candidates(canned_for_adapter.clone()),
            ) as Box<dyn ProviderAdapter>
        };
        let report = capture_missing_provider_sessions_once(&mut state, &mut adapter_for, true, 0)
            .expect("capture pass succeeds");
        assert!(
            report.assigned.is_empty(),
            "Codex no-expected same-cwd candidates with no positive identity must stay ambiguous, not global one-to-one assigned; report={report:?}"
        );
        assert_eq!(
            report
                .ambiguous
                .iter()
                .map(|item| item.agent_id.as_str())
                .collect::<Vec<_>>(),
            vec!["frontend", "ios-dev"],
            "both workers should be marked ambiguous instead of receiving weak zipped tuples"
        );
        let agents = state["agents"].as_object().expect("agents object");
        assert!(agents["frontend"].get("session_id").is_none());
        assert!(agents["ios-dev"].get("session_id").is_none());
    }

    #[test]
    fn codex_no_expected_single_candidate_without_identity_still_captures() {
        let mut state = serde_json::json!({
            "agents": {
                "subgreeter": {
                    "provider": "codex",
                    "status": "running",
                    "spawn_cwd": "/tmp/u1-cwd"
                }
            }
        });
        let mut canned = BTreeMap::new();
        canned.insert(
            "subgreeter".to_string(),
            vec![leader_like_candidate(
                "sess-sub-captured",
                "/Users/runner/.codex/sessions/2026/07/06/rollout-sub.jsonl",
            )],
        );
        let canned_for_adapter = canned.clone();
        let mut adapter_for = move |provider| {
            Box::new(
                test_support::CaptureCandidatesAdapter::new(provider, None, "")
                    .with_candidates(canned_for_adapter.clone()),
            ) as Box<dyn ProviderAdapter>
        };

        let report = capture_missing_provider_sessions_once(&mut state, &mut adapter_for, true, 0)
            .expect("capture pass succeeds");

        assert_eq!(report.assigned, vec!["subgreeter".to_string()]);
        assert!(report.ambiguous.is_empty(), "report={report:?}");
        assert_eq!(
            state["agents"]["subgreeter"]["session_id"].as_str(),
            Some("sess-sub-captured")
        );
    }

    #[test]
    fn codex_shared_single_candidate_without_identity_is_deferred() {
        let mut state = serde_json::json!({
            "agents": {
                "parent-peer": {
                    "provider": "codex",
                    "status": "running",
                    "spawn_cwd": "/tmp/u1-cwd"
                },
                "worker-a": {
                    "provider": "codex",
                    "status": "running",
                    "spawn_cwd": "/tmp/u1-cwd"
                }
            }
        });
        let candidate = leader_like_candidate(
            "019f3327-shared",
            "/Users/runner/.codex/sessions/2026/07/06/rollout-shared.jsonl",
        );
        let mut canned = BTreeMap::new();
        canned.insert("parent-peer".to_string(), vec![candidate.clone()]);
        canned.insert("worker-a".to_string(), vec![candidate]);
        let canned_for_adapter = canned.clone();
        let mut adapter_for = move |provider| {
            Box::new(
                test_support::CaptureCandidatesAdapter::new(provider, None, "")
                    .with_candidates(canned_for_adapter.clone()),
            ) as Box<dyn ProviderAdapter>
        };

        let report = capture_missing_provider_sessions_once(&mut state, &mut adapter_for, true, 0)
            .expect("capture pass succeeds");

        assert!(report.assigned.is_empty(), "report={report:?}");
        assert!(state["agents"]["parent-peer"].get("session_id").is_none());
        assert!(state["agents"]["worker-a"].get("session_id").is_none());
    }

    #[test]
    fn codex_embedded_identity_assigns_each_same_cwd_worker_to_own_rollout() {
        let mut state = serde_json::json!({
            "agents": {
                "frontend": {
                    "provider": "codex",
                    "status": "running",
                    "spawn_cwd": "/tmp/u1-cwd"
                },
                "ios-dev": {
                    "provider": "codex",
                    "status": "running",
                    "spawn_cwd": "/tmp/u1-cwd"
                }
            }
        });
        let frontend = CapturedSessionCandidate {
            embedded_agent_id: Some("frontend".to_string()),
            positive_agent_id_match: true,
            ..leader_like_candidate(
                "019f3327-frontend",
                "/Users/runner/.codex/sessions/2026/07/06/rollout-frontend.jsonl",
            )
        };
        let ios = CapturedSessionCandidate {
            embedded_agent_id: Some("ios-dev".to_string()),
            positive_agent_id_match: true,
            ..leader_like_candidate(
                "019f3327-ios-dev",
                "/Users/runner/.codex/sessions/2026/07/06/rollout-ios-dev.jsonl",
            )
        };
        let mut canned = BTreeMap::new();
        canned.insert("frontend".to_string(), vec![frontend]);
        canned.insert("ios-dev".to_string(), vec![ios]);
        let canned_for_adapter = canned.clone();
        let mut adapter_for = move |provider| {
            Box::new(
                test_support::CaptureCandidatesAdapter::new(provider, None, "")
                    .with_candidates(canned_for_adapter.clone()),
            ) as Box<dyn ProviderAdapter>
        };

        let report = capture_missing_provider_sessions_once(&mut state, &mut adapter_for, true, 0)
            .expect("capture pass succeeds");

        assert_eq!(
            report.assigned,
            vec!["frontend".to_string(), "ios-dev".to_string()]
        );
        assert!(report.ambiguous.is_empty());
        assert_eq!(
            state["agents"]["frontend"]["session_id"].as_str(),
            Some("019f3327-frontend")
        );
        assert_eq!(
            state["agents"]["ios-dev"]["session_id"].as_str(),
            Some("019f3327-ios-dev")
        );
    }

    #[test]
    fn apply_time_identity_guard_refuses_mismatched_candidate() {
        let mut state = serde_json::json!({
            "agents": {
                "frontend": {
                    "provider": "codex",
                    "status": "running",
                    "spawn_cwd": "/tmp/u1-cwd"
                }
            }
        });
        let candidate = CapturedSessionCandidate {
            embedded_agent_id: Some("ios-dev".to_string()),
            positive_agent_id_match: true,
            ..leader_like_candidate(
                "019f3327-c35a-7023-b3cd-1bea93a7a157",
                "/Users/runner/.codex/sessions/2026/07/06/rollout-ios-dev.jsonl",
            )
        };
        let mut canned = BTreeMap::new();
        canned.insert("frontend".to_string(), vec![candidate]);
        let canned_for_adapter = canned.clone();
        let mut adapter_for = move |provider| {
            Box::new(
                test_support::CaptureCandidatesAdapter::new(provider, None, "")
                    .with_candidates(canned_for_adapter.clone()),
            ) as Box<dyn ProviderAdapter>
        };

        let report = capture_missing_provider_sessions_once(&mut state, &mut adapter_for, true, 0)
            .expect("capture pass succeeds");

        assert!(report.assigned.is_empty());
        assert_eq!(report.identity_mismatches.len(), 1);
        assert_eq!(report.identity_mismatches[0].agent_id, "frontend");
        assert_eq!(report.identity_mismatches[0].embedded_agent_id, "ios-dev");
        assert!(state["agents"]["frontend"].get("session_id").is_none());
        assert_eq!(
            state["agents"]["frontend"]["capture_state"].as_str(),
            Some("session_identity_mismatch")
        );
    }

    /// P0 RED-2: same shape but with a positive_agent_id_match candidate →
    /// must capture (positive agent id is authoritative for Claude
    /// no-expected).
    #[test]
    fn claude_no_expected_positive_worker_candidate_still_captures() {
        let mut state = serde_json::json!({
            "agents": {
                "release_engineer": {
                    "provider": "claude",
                    "status": "running",
                    "spawn_cwd": "/tmp/u1-cwd"
                }
            }
        });
        let mut canned = BTreeMap::new();
        canned.insert(
            "release_engineer".to_string(),
            vec![worker_owned_candidate(
                "abc12345-worker-owned",
                "/Users/runner/.claude/projects/-Users-runner-team/abc12345.jsonl",
            )],
        );
        let canned_for_adapter = canned.clone();
        let mut adapter_for = move |provider| {
            Box::new(
                test_support::CaptureCandidatesAdapter::new(provider, None, "")
                    .with_candidates(canned_for_adapter.clone()),
            ) as Box<dyn ProviderAdapter>
        };
        let report = capture_missing_provider_sessions_once(&mut state, &mut adapter_for, true, 0)
            .expect("capture pass succeeds");
        assert_eq!(
            report.assigned,
            vec!["release_engineer".to_string()],
            "Claude no-expected + positive_agent_id candidate MUST capture; got {:?}",
            report.assigned
        );
    }

    /// P0 RED-3: leader_receiver under teams.<key> with provider session
    /// fields must exclude that session from worker capture even if the
    /// candidate would otherwise match.
    #[test]
    fn claimed_session_keys_include_team_scoped_leader_receiver() {
        let mut state = serde_json::json!({
            "agents": {
                "release_engineer": {
                    "provider": "claude",
                    "status": "running",
                    "spawn_cwd": "/tmp/u1-cwd"
                }
            },
            "teams": {
                "teamA": {
                    "leader_receiver": {
                        "session_id": "leader-session-id-zzz",
                        "rollout_path": "/Users/runner/.claude/projects/-Users-runner-team/zzz.jsonl"
                    }
                }
            }
        });
        let mut canned = BTreeMap::new();
        canned.insert(
            "release_engineer".to_string(),
            vec![worker_owned_candidate(
                "leader-session-id-zzz",
                "/Users/runner/.claude/projects/-Users-runner-team/zzz.jsonl",
            )],
        );
        let canned_for_adapter = canned.clone();
        let mut adapter_for = move |provider| {
            Box::new(
                test_support::CaptureCandidatesAdapter::new(provider, None, "")
                    .with_candidates(canned_for_adapter.clone()),
            ) as Box<dyn ProviderAdapter>
        };
        let report = capture_missing_provider_sessions_once(&mut state, &mut adapter_for, true, 0)
            .expect("capture pass succeeds");
        assert!(
            report.assigned.is_empty(),
            "worker candidate that collides with team-scoped leader_receiver \
             session MUST be excluded by claimed_provider_session_keys; got {:?}",
            report.assigned
        );
    }

    #[test]
    fn pending_capture_state_stays_pending_until_a_trigger_expires() {
        let old = (chrono::Utc::now() - chrono::Duration::seconds(60)).to_rfc3339();
        let mut agent = serde_json::Map::new();
        agent.insert("spawned_at".to_string(), serde_json::json!(old));
        assert_eq!(
            super::classify_pending_capture_state(&agent, 0),
            "pending_first_turn"
        );

        let trigger = (chrono::Utc::now() - chrono::Duration::seconds(20)).to_rfc3339();
        agent.insert("first_send_at".to_string(), serde_json::json!(trigger));
        assert_eq!(
            super::classify_pending_capture_state(&agent, 0),
            "transcript_missing"
        );
    }

    #[test]
    fn pending_context_fork_keeps_typed_state_until_trigger_grace_expires() {
        let old = (chrono::Utc::now() - chrono::Duration::seconds(60)).to_rfc3339();
        let mut agent = serde_json::Map::new();
        agent.insert("spawned_at".to_string(), serde_json::json!(old));
        agent.insert(
            "capture_state".to_string(),
            serde_json::json!("pending_context_fork"),
        );
        assert_eq!(
            super::classify_pending_capture_state(&agent, 0),
            "pending_context_fork"
        );
        let trigger = (chrono::Utc::now() - chrono::Duration::seconds(20)).to_rfc3339();
        agent.insert("first_send_at".to_string(), serde_json::json!(trigger));
        assert_eq!(
            super::classify_pending_capture_state(&agent, 0),
            "transcript_missing"
        );
    }

    fn pending_session_capture<F>(
        agent_id: &str,
        agent: &Value,
        adapter_for: &mut F,
    ) -> Option<PendingSessionCapture>
    where
        F: FnMut(Provider) -> Box<dyn ProviderAdapter>,
    {
        pending_session_capture_with_policy(agent_id, agent, adapter_for, false)
    }

    #[test]
    fn canonical_pending_capture_preserves_legacy_missing_boundary() {
        let agent = serde_json::json!({
            "provider": "copilot",
            "status": "running",
            "spawn_cwd": "/tmp/u1-cwd",
            "capture_state": "pending_first_turn"
        });
        let mut adapter_for = crate::provider::get_adapter;
        let pending = pending_session_capture("clone", &agent, &mut adapter_for)
            .expect("legacy row still participates in canonical capture");
        assert_eq!(pending.context.spawned_at, None);
    }

    #[test]
    fn existing_team_session_is_rejected_while_fresh_candidate_is_accepted() {
        let mut state = serde_json::json!({
            "session_name": "current",
            "agents": {
                "clone": {
                    "provider": "copilot",
                    "status": "running",
                    "spawn_cwd": "/tmp/u1-cwd"
                }
            },
            "teams": {
                "archived": {
                    "agents": {
                        "old-seat": {
                            "provider": "copilot",
                            "session_id": "stale-session",
                            "rollout_path": "/tmp/stale.jsonl"
                        }
                    }
                }
            }
        });
        let mut canned = BTreeMap::new();
        canned.insert(
            "clone".to_string(),
            vec![
                worker_owned_candidate("stale-session", "/tmp/stale.jsonl"),
                worker_owned_candidate("fresh-session", "/tmp/fresh.jsonl"),
            ],
        );
        let canned_for_adapter = canned.clone();
        let mut adapter_for = move |provider| {
            Box::new(
                test_support::CaptureCandidatesAdapter::new(provider, None, "")
                    .with_candidates(canned_for_adapter.clone()),
            ) as Box<dyn ProviderAdapter>
        };

        let report = capture_missing_provider_sessions_once(&mut state, &mut adapter_for, true, 0)
            .expect("capture pass succeeds");

        assert_eq!(report.assigned, vec!["clone".to_string()]);
        assert_eq!(
            state["agents"]["clone"]["session_id"].as_str(),
            Some("fresh-session")
        );
    }

    #[test]
    fn capture_pass_keeps_pending_agent_when_one_adapter_capture_fails() {
        let mut state = serde_json::json!({
            "agents": {
                "bad": {
                    "provider": "copilot",
                    "status": "running",
                    "spawn_cwd": "/tmp/u1-bad"
                },
                "good": {
                    "provider": "copilot",
                    "status": "running",
                    "spawn_cwd": "/tmp/u1-good"
                }
            }
        });
        let mut adapter_for = |provider| {
            Box::new(test_support::CaptureCandidatesAdapter::new(
                provider,
                Some("bad"),
                "capture exploded",
            )) as Box<dyn ProviderAdapter>
        };

        let report = capture_missing_provider_sessions_once(&mut state, &mut adapter_for, true, 0)
            .expect("one agent capture failure must not abort the whole pass");

        assert_eq!(report.pending, vec!["bad".to_string(), "good".to_string()]);
        assert_eq!(report.assigned, Vec::<String>::new());
        assert_eq!(
            report.candidate_count_by_agent.get("good"),
            Some(&0),
            "the non-failing agent must still be probed"
        );
        assert_eq!(
            report.capture_failures,
            vec![SessionCaptureFailure {
                agent_id: "bad".to_string(),
                error: "provider io error: capture exploded".to_string(),
            }]
        );
    }

    /// RM-039-SESS-001 step 1 (architect verdict 2026-06-22): the
    /// `agent_session_complete` predicate must NOT treat a non-empty
    /// `rollout_path` as complete when the file does not exist. The
    /// historical bug was that a stale-positive capture tuple
    /// (`session_id` + `rollout_path` both present, but the path had
    /// been rotated away by the provider) was reported as complete and
    /// blocked `pending_session_capture` from recapturing. Now the
    /// predicate returns false if the path does not exist, so the
    /// session is re-evaluated on the next convergence tick.
    #[test]
    fn rm039_sess001_agent_session_complete_requires_existing_rollout_path() {
        // Case 1: session_id + rollout_path both non-empty, path absent.
        let missing = "/tmp/ta-rm039-sess001-nonexistent-rollout.jsonl";
        // Guard against a previous test run leaving the file behind.
        let _ = std::fs::remove_file(missing);
        let agent_stale = serde_json::json!({
            "session_id": "sess-stale-positive",
            "rollout_path": missing,
        });
        assert!(
            !agent_session_complete(&agent_stale),
            "RM-039-SESS-001: stale-positive tuple (session_id + missing rollout_path) \
             must NOT be reported complete"
        );

        // Case 2: session_id + rollout_path both non-empty, path exists.
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let existing = std::env::temp_dir().join(format!(
            "ta-rm039-sess001-existing-{}-{}.jsonl",
            std::process::id(),
            n
        ));
        std::fs::write(&existing, b"{}\n").expect("write fixture rollout file");
        // 0.4.6 tuple-atomic contract: `agent_session_complete` now requires
        // the full authoritative tuple (session_id + rollout_path +
        // captured_at + captured_via), not just session_id + rollout_path.
        // Pre-0.4.6 partial tuples are no longer treated as complete.
        let agent_complete = serde_json::json!({
            "session_id": "sess-real",
            "rollout_path": existing.to_string_lossy(),
            "captured_at": "2026-06-25T10:00:00+00:00",
            "captured_via": "session.captured",
        });
        assert!(
            agent_session_complete(&agent_complete),
            "0.4.6: agent with full tuple (session_id + rollout_path + captured_at + captured_via) + existing rollout file is complete"
        );
        let _ = std::fs::remove_file(&existing);

        // Case 3: empty session_id must still fail completeness regardless.
        let agent_no_session = serde_json::json!({
            "session_id": "",
            "rollout_path": "/tmp/whatever",
        });
        assert!(!agent_session_complete(&agent_no_session));

        // Case 4: empty rollout_path remains incomplete (legacy contract).
        let agent_no_path = serde_json::json!({
            "session_id": "sess-x",
            "rollout_path": "",
        });
        assert!(!agent_session_complete(&agent_no_path));
    }

    /// Stage 1 amendment regression (architect direction 2026-06-23,
    /// S1-CAPTURE-002): two pending agents, each with a distinct
    /// `_pending_session_id`. Each agent's candidate list contains ONLY its
    /// own expected transcript (no positive worker identity hint, no path
    /// agent id hint — the file basename is just a UUID). Pre-fix, the
    /// allocator's `allocate_global_one_to_one` zipped agents (sorted by
    /// agent_id) with candidates (sorted by candidate-key), producing CROSS
    /// assignments that the mismatch guard then rejected — leaving both
    /// agents `attribution_ambiguous`. Post-fix, the ExpectedSessionId
    /// pre-pass binds each agent to its own expected candidate before any
    /// global one-to-one runs.
    #[test]
    fn capture_allocator_expected_session_id_binds_each_worker_to_its_own_transcript() {
        // 0.4.6 P0 amendment: Claude no longer carries _pending_session_id
        // (fresh spawn doesn't inject --session-id; capture anchors on
        // cwd+spawned_at+identity). The ExpectedSessionId pre-pass remains
        // valid for providers that DO use expected_session_id (Copilot is the
        // only one left that honors framework-supplied --session-id). Switch
        // this test to Copilot to preserve the pre-pass invariant coverage.
        use crate::provider::{CaptureVia, Confidence, RolloutPath};
        let dir = std::env::temp_dir().join(format!("ta-stage1-allocator-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let rollout_a = dir.join("9a2d1668.jsonl");
        let rollout_b = dir.join("3e824e89.jsonl");
        std::fs::write(&rollout_a, b"{}\n").unwrap();
        std::fs::write(&rollout_b, b"{}\n").unwrap();
        let candidate_a = CapturedSessionCandidate {
            captured: CapturedSession {
                session_id: Some(SessionId::new("9a2d1668-8987-4c36-8bde-a5135b10da02")),
                rollout_path: Some(RolloutPath::new(rollout_a.clone())),
                captured_via: CaptureVia::FsWatch,
                attribution_confidence: Confidence::High,
                spawn_cwd: dir.clone(),
            },
            embedded_agent_id: None,
            positive_agent_id_match: false,
            agent_path_match: false,
        };
        let candidate_b = CapturedSessionCandidate {
            captured: CapturedSession {
                session_id: Some(SessionId::new("3e824e89-25ac-4b3f-b272-b4f733f6403c")),
                rollout_path: Some(RolloutPath::new(rollout_b.clone())),
                captured_via: CaptureVia::FsWatch,
                attribution_confidence: Confidence::High,
                spawn_cwd: dir.clone(),
            },
            embedded_agent_id: None,
            positive_agent_id_match: false,
            agent_path_match: false,
        };
        let mut candidates_by_agent: BTreeMap<String, Vec<CapturedSessionCandidate>> =
            BTreeMap::new();
        candidates_by_agent.insert("copilot-a".to_string(), vec![candidate_a.clone()]);
        candidates_by_agent.insert("copilot-b".to_string(), vec![candidate_b.clone()]);

        let cwd_str = dir.to_string_lossy().to_string();
        let mut state = serde_json::json!({
            "agents": {
                "copilot-a": {
                    "provider": "copilot",
                    "status": "running",
                    "spawn_cwd": cwd_str,
                    "_pending_session_id": "9a2d1668-8987-4c36-8bde-a5135b10da02"
                },
                "copilot-b": {
                    "provider": "copilot",
                    "status": "running",
                    "spawn_cwd": cwd_str,
                    "_pending_session_id": "3e824e89-25ac-4b3f-b272-b4f733f6403c"
                }
            }
        });
        let adapter = test_support::CaptureCandidatesAdapter::new(Provider::Copilot, None, "")
            .with_candidates(candidates_by_agent);
        let mut adapter_for =
            move |_provider| Box::new(adapter.clone()) as Box<dyn ProviderAdapter>;

        let report = capture_missing_provider_sessions_once(&mut state, &mut adapter_for, true, 0)
            .expect("allocator pass should succeed");

        // ExpectedSessionId pre-pass must bind each agent to its own
        // expected transcript. No cross-assignment, no ambiguous mark.
        let agents = state["agents"].as_object().expect("agents object");
        assert_eq!(
            agents["copilot-a"]["session_id"].as_str(),
            Some("9a2d1668-8987-4c36-8bde-a5135b10da02"),
            "Stage 1 fix: copilot-a must bind to its own expected transcript; \
             state.copilot-a={}",
            agents["copilot-a"]
        );
        assert_eq!(
            agents["copilot-b"]["session_id"].as_str(),
            Some("3e824e89-25ac-4b3f-b272-b4f733f6403c"),
            "Stage 1 fix: copilot-b must bind to its own expected transcript; \
             state.copilot-b={}",
            agents["copilot-b"]
        );
        assert!(
            agents["copilot-a"]
                .get("attribution_ambiguous")
                .is_none_or(|v| v.as_bool() != Some(true)),
            "Stage 1 fix: copilot-a must NOT be flagged ambiguous after the \
             expected-id pre-pass bound it; state.copilot-a={}",
            agents["copilot-a"]
        );
        assert!(
            agents["copilot-b"]
                .get("attribution_ambiguous")
                .is_none_or(|v| v.as_bool() != Some(true)),
            "Stage 1 fix: copilot-b must NOT be flagged ambiguous; \
             state.copilot-b={}",
            agents["copilot-b"]
        );
        assert_eq!(
            report.ambiguous.len(),
            0,
            "Stage 1 fix: capture report must record zero ambiguous; report={report:?}"
        );

        let _ = std::fs::remove_file(&rollout_a);
        let _ = std::fs::remove_file(&rollout_b);
        let _ = std::fs::remove_dir(&dir);
    }

    #[test]
    fn copilot_exact_session_id_does_not_collide_on_shared_store_path() {
        use crate::provider::{CaptureVia, Confidence, RolloutPath};
        let dir =
            std::env::temp_dir().join(format!("ta-copilot-shared-store-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = dir.join("session-store.db");
        std::fs::write(&store, b"fixture").unwrap();
        let expected = "22222222-2222-4222-8222-222222222222";
        let candidate = CapturedSessionCandidate {
            captured: CapturedSession {
                session_id: Some(SessionId::new(expected)),
                rollout_path: Some(RolloutPath::new(store.clone())),
                captured_via: CaptureVia::FsWatch,
                attribution_confidence: Confidence::High,
                spawn_cwd: dir.clone(),
            },
            embedded_agent_id: None,
            positive_agent_id_match: false,
            agent_path_match: false,
        };
        let mut by_agent = BTreeMap::new();
        by_agent.insert("clone".to_string(), vec![candidate]);
        let mut state = serde_json::json!({
            "agents": {
                "source": {
                    "provider": "copilot",
                    "status": "running",
                    "spawn_cwd": dir.to_string_lossy(),
                    "session_id": "11111111-1111-4111-8111-111111111111",
                    "rollout_path": store.to_string_lossy(),
                    "captured_at": "2026-07-22T01:00:00+00:00",
                    "captured_via": "fs_watch"
                },
                "clone": {
                    "provider": "copilot",
                    "status": "running",
                    "spawn_cwd": dir.to_string_lossy(),
                    "spawned_at": "2026-07-22T02:00:00+00:00",
                    "_pending_session_id": expected
                }
            }
        });
        let adapter = test_support::CaptureCandidatesAdapter::new(Provider::Copilot, None, "")
            .with_candidates(by_agent);
        let mut adapter_for =
            move |_provider| Box::new(adapter.clone()) as Box<dyn ProviderAdapter>;

        let report = capture_missing_provider_sessions_once(&mut state, &mut adapter_for, true, 0)
            .expect("capture shared Copilot store");

        assert_eq!(report.assigned, vec!["clone".to_string()]);
        assert_eq!(state["agents"]["clone"]["session_id"], expected);
        assert_eq!(
            state["agents"]["clone"]["rollout_path"],
            store.to_string_lossy().as_ref()
        );
        assert_eq!(
            state["agents"]["source"]["session_id"],
            "11111111-1111-4111-8111-111111111111"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// E57 RED postflight (lane-046-capture-gap): `recover_resume_session_from_events`
    /// must refuse to repair a worker's session from a stale `session.captured`
    /// event whose rollout file is a Claude LEADER transcript
    /// (`customTitle == "claude leader"`). Without this filter, a fresh restart
    /// after a pre-fix run still pulls the leader transcript onto a worker via
    /// captured_via=event_log_repair (Mac mini evidence:
    /// resume.session_repaired session_id=ea059b82 → release-engineer).
    #[test]
    fn e57_recover_resume_refuses_claude_leader_marker_rollout() {
        use std::io::Write;
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let uniq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let workspace =
            std::env::temp_dir().join(format!("ta-e57-recover-{}-{}", std::process::id(), uniq));
        let _ = std::fs::remove_dir_all(&workspace);
        std::fs::create_dir_all(&workspace).expect("workspace");

        // Write a leader-marker rollout file (claude TUI leader transcript).
        let rollout = workspace.join("ea059b82-leader.jsonl");
        let mut f = std::fs::File::create(&rollout).expect("rollout");
        writeln!(
            f,
            "{{\"customTitle\":\"claude leader\",\"sessionId\":\"ea059b82-c53e-4654-9590-9f3e6d46f0ca\",\"cwd\":\"/tmp/e57\"}}"
        )
        .unwrap();
        writeln!(f, "{{\"role\":\"user\",\"content\":\"hi\"}}").unwrap();
        drop(f);

        // Write a `session.captured` event into events.jsonl pointing
        // release-engineer at the leader rollout — simulates the stale
        // pre-fix event that triggered the bug.
        let event_log = crate::event_log::EventLog::new(&workspace);
        event_log
            .write(
                "session.captured",
                serde_json::json!({
                    "agent_id": "release-engineer",
                    "provider": "claude",
                    "session_id": "ea059b82-c53e-4654-9590-9f3e6d46f0ca",
                    "rollout_path": rollout.to_string_lossy().to_string(),
                    "captured_via": "fs_watch",
                }),
            )
            .expect("event write");

        let previous = serde_json::json!({
            "provider": "claude",
            "session_id": null,
            "rollout_path": null,
        });
        let adapter = test_support::CaptureCandidatesAdapter::new(Provider::Claude, None, "");
        let exclude = BTreeSet::new();
        let result = recover_resume_session_from_events(
            &workspace,
            "release-engineer",
            &previous,
            &adapter,
            crate::provider::AuthMode::Subscription,
            &exclude,
        )
        .expect("recover call ok");

        assert!(
            result.is_none(),
            "E57 postflight: recover_resume_session_from_events must REFUSE \
             to repair from a Claude leader-marker rollout (event_log_repair \
             cannot resurrect a stale leader-to-worker assignment); got {result:?}"
        );

        let _ = std::fs::remove_file(&rollout);
        let _ = std::fs::remove_file(workspace.join(".team/logs/events.jsonl"));
        let _ = std::fs::remove_dir_all(workspace.join(".team"));
        let _ = std::fs::remove_dir_all(&workspace);
    }

    /// S1-CAPTURE-001 (0.4.8): pending mismatch guard. When fresh-start has
    /// written a new `_pending_session_id` but the old authoritative
    /// `session_id` is still present and differs, `agent_session_complete`
    /// must return false so capture re-runs and re-binds to the new process.
    /// Without this, the historical poison state (old + new coexist) lets
    /// the stale rollout look authoritative.
    #[test]
    fn agent_session_complete_returns_false_on_pending_mismatch() {
        let dir = std::env::temp_dir().join(format!("ta-pending-mismatch-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let rollout = dir.join("old.jsonl");
        std::fs::write(&rollout, "{\"type\":\"assistant\"}\n").unwrap();

        let agent = serde_json::json!({
            "provider": "claude",
            "session_id": "old",
            "rollout_path": rollout.to_string_lossy(),
            "captured_at": "2026-01-01T00:00:00+00:00",
            "captured_via": "fs_watch",
            "_pending_session_id": "new",
        });

        assert!(
            !super::agent_session_complete(&agent),
            "S1-CAPTURE-001: pending != session_id must force incomplete \
             (capture must re-attribute to new session)"
        );

        // Sanity: when they match, complete is true.
        let agent_match = serde_json::json!({
            "provider": "claude",
            "session_id": "new",
            "rollout_path": rollout.to_string_lossy(),
            "captured_at": "2026-01-01T00:00:00+00:00",
            "captured_via": "fs_watch",
            "_pending_session_id": "new",
        });
        assert!(
            super::agent_session_complete(&agent_match),
            "pending == session_id (in-progress capture confirmed): must be complete"
        );

        let _ = std::fs::remove_file(&rollout);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// S1-CAPTURE-001 (0.4.8): apply_captured_session clears
    /// `_pending_session_id` and stamps `capture_state="captured"` so the
    /// pending-mismatch guard doesn't fire on subsequent reads.
    #[test]
    fn apply_captured_session_clears_pending_and_stamps_capture_state() {
        let mut agent = serde_json::Map::new();
        agent.insert(
            "_pending_session_id".to_string(),
            serde_json::json!("new-sess"),
        );
        let captured = CapturedSession {
            session_id: Some(SessionId::new("new-sess")),
            rollout_path: Some(RolloutPath::new(PathBuf::from("/tmp/new.jsonl"))),
            captured_via: CaptureVia::FsWatch,
            attribution_confidence: Confidence::High,
            spawn_cwd: PathBuf::from("/tmp/cwd"),
        };
        let written = super::apply_captured_session(&mut agent, &captured);
        assert!(written, "apply must accept valid captured");
        assert!(
            agent.get("_pending_session_id").is_none(),
            "S1-CAPTURE-001: _pending_session_id must be removed after capture \
             (agent={agent:?})"
        );
        assert_eq!(
            agent
                .get("capture_state")
                .and_then(serde_json::Value::as_str),
            Some("captured"),
            "S1-CAPTURE-001: capture_state must be stamped 'captured'"
        );
    }
}
