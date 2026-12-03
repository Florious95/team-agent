//! Legacy coordinator compatibility types and wire constants.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

// ===========================================================================
// CONSTANTS(metadata.py:13 / __main__.py:101)
// ===========================================================================

/// `COORDINATOR_PROTOCOL_VERSION = 2`(`metadata.py:13`)。bump 即触发
/// `coordinator.restart_incompatible`。健康判定的三元之一。
pub const PROTOCOL_VERSION: u32 = 2;



// ===========================================================================
// NEWTYPES(§3:Pid / WorkspacePath 不与裸 int/PathBuf 混传)
// ===========================================================================

/// OS pid(`metadata.py` / `pid_is_running` / stop)。避免与其他 int id 混传。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Pid(pub u32);

impl Pid {
    /// ---
    /// purpose: 把裸 OS pid 包成 newtype，杜绝与其他 int id 混传
    /// params:
    ///   pid: OS 进程号，不做存活或有效性校验
    /// returns: 承载该 pid 的 newtype
    /// ---
    pub fn new(pid: u32) -> Self {
        Self(pid)
    }
    /// ---
    /// purpose: 取回底层裸 pid，供需要 OS 接口的调用方使用
    /// returns: 构造时传入的 pid 原值
    /// ---
    pub fn get(self) -> u32 {
        self.0
    }
}

impl std::fmt::Display for Pid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// resolve()'d workspace 路径(`Path(args.workspace).resolve()`,`__main__.py:31`)。
/// tick/health/start/stop 全以它为 key —— 不与裸 `PathBuf` 混。
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct WorkspacePath(pub PathBuf);

impl WorkspacePath {
    /// ---
    /// purpose: 把一个路径包成 workspace newtype，作为 tick/health/start/stop 的统一 key
    /// params:
    ///   p: workspace 根路径。调用方负责先 resolve；本构造不做规范化也不校验存在性
    /// returns: 承载该路径的 newtype
    /// ---
    pub fn new(p: impl Into<PathBuf>) -> Self {
        Self(p.into())
    }
    /// ---
    /// purpose: 借出底层路径，供文件系统与子进程参数使用
    /// returns: 构造时传入的路径原值的借用
    /// ---
    pub fn as_path(&self) -> &Path {
        &self.0
    }
}

// ===========================================================================
// §19 散字符串态 → 穷尽 enum
// ===========================================================================

/// metadata `source`(`__main__.py:34` boot / `lifecycle.py:119` start)。仅两调用点 → enum。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MetadataSource {
    Boot,
    Start,
}

/// health dict `status`(`lifecycle.py:30,34,38-46`)。
/// **ADJUDICATION**:与 `crate::provider::HealthStatus`(agent health label,大写)**不同概念** ——
/// 那是 worker agent 健康标签,本 enum 是 *coordinator daemon* 进程健康态 → 命名 `CoordinatorHealthStatus` 避撞。
/// `ok` 由 `running ∧ metadata_ok ∧ schema_ok` 三者合取得出(`lifecycle.py:38`),不在此 enum 内。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoordinatorHealthStatus {
    /// pid 文件不存在(`lifecycle.py:30`)。
    Missing,
    /// pid 文件存在但非整数(`lifecycle.py:34`)。
    InvalidPid,
    /// pid 存活(`lifecycle.py:41`)。
    Running,
    /// pid 文件存在但进程已死(`lifecycle.py:41`)。
    Stale,
}


/// `stop_coordinator` 结果 status(`lifecycle.py:232,238,243,247`)。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopOutcome {
    /// pid 文件不存在(`lifecycle.py:232`)。
    Missing,
    /// pid 非整数 → 清文件返回(`lifecycle.py:238`)。
    InvalidPidRemoved,
    /// The pid file points to a live process owned by another workspace.
    NotOwned,
    /// SIGTERM 失败(`lifecycle.py:243`)。
    KillFailed,
    /// SIGTERM + 清 pid/meta 成功(`lifecycle.py:247`)。
    Stopped,
}


/// 孤儿分类 reason(`orphan_cleanup.py:87-100`)。携带 hint 数据 → enum(非散字符串)。
/// **ADJUDICATION**:orphan_cleanup 的完整 SIGTERM/SIGKILL 升级逻辑归 step 14 诊断面;
/// 本 step 拥有 reason 分类 enum 是因为 daemon 自终止(Gap 37b)与诊断共享它(card §35)。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum OrphanReason {
    /// Workspace evidence without a live team owner; report only.
    Unowned,
    /// workspace 目录已不存在(`orphan_cleanup.py`)。
    WorkspacePathMissing,
    /// 临时目录模式命中(携带 hint,如 `/var/folders/...team-agent-watcher-dedupe-*`)。
    EphemeralTempdirPattern { hint: String },
    /// workspace 仍在 → 不是孤儿。
    WorkspaceAlive,
    /// workspace 仍存在,但 coordinator metadata 不指向该 pid/schema。
    MetadataMismatch,
    /// ps 列表仍有命令残留,但 pid 已不再存活。
    PidNotRunning,
}

// ===========================================================================
// CoordinatorMetadata(metadata.py:50-57)
// ===========================================================================

/// `coordinator.json` 内容(`metadata.py:50-57`)。serde 字段名锁死稳定 JSON 契约。
/// 健康判定需三元全等:`pid == 实际 ∧ protocol_version == PROTOCOL_VERSION ∧
/// message_store_schema_version == SCHEMA_VERSION`(`metadata.py:37-43`)。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoordinatorMetadata {
    pub pid: Pid,
    pub protocol_version: u32,
    pub message_store_schema_version: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binary_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binary_version: Option<String>,
    pub source: MetadataSource,
    /// ISO8601(`datetime.now(timezone.utc).isoformat()`,`metadata.py:56`)。
    pub updated_at: String,
}

/// Current coordinator daemon binary identity. Version comes from the compiled
/// package; path comes from the currently executing CLI binary, not PATH.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoordinatorBinaryIdentity {
    pub binary_path: String,
    pub binary_version: String,
}

/// Caller-relative daemon binary identity relation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoordinatorBinaryIdentityRelation {
    Same,
    CallerNewerThanDaemon,
    DaemonNewerThanCaller,
    SameVersionPathMismatch,
    Unknown,
}

impl CoordinatorBinaryIdentityRelation {
    /// ---
    /// purpose: 把「调用方二进制相对 daemon 二进制」的关系映射成稳定 wire 字符串
    /// returns: 五个稳定串之一（same / caller_newer_than_daemon / daemon_newer_than_caller / same_version_path_mismatch / unknown）；这些值进事件与 status 输出，已发布的不可改写
    /// ---
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Same => "same",
            Self::CallerNewerThanDaemon => "caller_newer_than_daemon",
            Self::DaemonNewerThanCaller => "daemon_newer_than_caller",
            Self::SameVersionPathMismatch => "same_version_path_mismatch",
            Self::Unknown => "unknown",
        }
    }
}

/// Stable machine-readable reason for coordinator metadata rejection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoordinatorMetadataMismatchReason {
    MetadataMissing,
    PidMismatch,
    ProtocolVersionMismatch,
    MessageStoreSchemaVersionMismatch,
    BinaryIdentityMissing,
    BinaryVersionMismatch,
    BinaryPathMismatch,
}

impl CoordinatorMetadataMismatchReason {
    /// ---
    /// purpose: 把 coordinator metadata 被拒的原因映射成稳定 wire 字符串
    /// returns: 七个稳定串之一（metadata_missing / pid_mismatch / protocol_version_mismatch / message_store_schema_version_mismatch / binary_identity_missing / binary_version_mismatch / binary_path_mismatch）；进 HealthReport 与事件，已发布的不可改写
    /// ---
    pub fn as_str(self) -> &'static str {
        match self {
            Self::MetadataMissing => "metadata_missing",
            Self::PidMismatch => "pid_mismatch",
            Self::ProtocolVersionMismatch => "protocol_version_mismatch",
            Self::MessageStoreSchemaVersionMismatch => "message_store_schema_version_mismatch",
            Self::BinaryIdentityMissing => "binary_identity_missing",
            Self::BinaryVersionMismatch => "binary_version_mismatch",
            Self::BinaryPathMismatch => "binary_path_mismatch",
        }
    }
}

// ===========================================================================
// SchemaHealth(lifecycle.py:197-226)
// ===========================================================================

/// Legacy message-store compatibility fields retained on health reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaHealth {
    /// `schema_ok`(`lifecycle.py:222/201`)。
    pub ok: bool,
    /// 当前 `MessageStore::SCHEMA_VERSION`(`lifecycle.py:198`)。
    pub schema_version: i64,
    /// `None` ⇔ `ok == true`。
    pub error: Option<String>,
    /// 修复 hint(`_SCHEMA_ACTION_HINT`,`lifecycle.py:131-135`);仅 error 时填。
    pub action: Option<String>,
}

// ===========================================================================
// health / start / stop report 结构(lifecycle.py:39-247 typed 版)
// ===========================================================================


/// `stop_coordinator` 错误。
#[derive(Debug, Error)]
pub enum StopError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

/// `coordinator_health` 结果(`lifecycle.py:39-46` typed 版)。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HealthReport {
    /// `running ∧ metadata_ok ∧ schema_ok`(`lifecycle.py:38`)。
    pub ok: bool,
    pub status: CoordinatorHealthStatus,
    pub pid: Option<Pid>,
    pub metadata: Option<CoordinatorMetadata>,
    /// 三元全等(`coordinator_metadata_ok`,`metadata.py:37-43`)。
    pub metadata_ok: bool,
    pub process_running: bool,
    /// pid/protocol/schema match; excludes daemon binary identity.
    pub wire_metadata_ok: bool,
    pub binary_identity_ok: bool,
    pub binary_identity_relation: CoordinatorBinaryIdentityRelation,
    /// A live daemon that can process this workspace's queue.
    pub service_available: bool,
    pub metadata_mismatch_reason: Option<String>,
    pub current_binary_identity: CoordinatorBinaryIdentity,
    pub schema: SchemaHealth,
}


/// `stop_coordinator` 结果(`lifecycle.py:232-247` typed 版)。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StopReport {
    pub ok: bool,
    pub status: StopOutcome,
    pub pid: Option<Pid>,
}

// ===========================================================================
