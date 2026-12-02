//! Passive compatibility checks for persisted legacy metadata.
use super::{
    health::coordinator_meta_path,
    types::{
        CoordinatorBinaryIdentity, CoordinatorBinaryIdentityRelation, CoordinatorMetadata,
        CoordinatorMetadataMismatchReason, Pid, WorkspacePath, PROTOCOL_VERSION,
    },
};
use std::path::{Path, PathBuf};

/// `read_coordinator_metadata`(`metadata.py:28-34`)。读 `coordinator.json`;损坏/缺失/非 dict → `None`。
/// ---
/// purpose: 读出已落盘的 coordinator.json
/// params:
///   workspace: workspace 根
/// returns: 解析成功才有值；文件缺失、读不动或 JSON 形状不符一律为 None，绝不返回半份 metadata
/// ---
pub fn read_coordinator_metadata(workspace: &WorkspacePath) -> Option<CoordinatorMetadata> {
    let text = std::fs::read_to_string(coordinator_meta_path(workspace)).ok()?;
    serde_json::from_str(&text).ok()
}

/// ---
/// purpose: 给出「当前这个 CLI 二进制」的身份，用于和 daemon 已记录的身份比对
/// returns: 路径取自当前可执行文件（尽量 canonicalize）而非 PATH 查找，版本取自编译进来的包版本；路径取不到时退化成 <unknown>。测试可用 TEAM_AGENT_TEST_CALLER_BINARY_IDENTITY 覆盖，且只有两字段都非空才采信
/// ---
pub fn current_coordinator_binary_identity() -> CoordinatorBinaryIdentity {
    if let Ok(raw) = std::env::var("TEAM_AGENT_TEST_CALLER_BINARY_IDENTITY") {
        if let Ok(identity) = serde_json::from_str::<CoordinatorBinaryIdentity>(&raw) {
            if !identity.binary_path.is_empty() && !identity.binary_version.is_empty() {
                return identity;
            }
        }
    }
    let binary_path = std::env::current_exe()
        .map(|path| path.canonicalize().unwrap_or(path))
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "<unknown>".to_string());
    CoordinatorBinaryIdentity {
        binary_path,
        binary_version: crate::packaging::Version::current().as_str().to_string(),
    }
}

/// `coordinator_metadata_ok` now includes daemon binary identity in addition
/// to the original pid/protocol/schema tuple.
/// ---
/// purpose: 判断已落盘 metadata 是否与当前事实完全一致
/// params:
///   metadata: 已读出的 coordinator.json；None 视为不一致
///   pid: 实际观测到的 daemon pid
/// returns: pid、协议版本、message store schema 版本、以及 daemon 二进制身份四者全对才为 true
/// ---
pub fn coordinator_metadata_ok(metadata: Option<&CoordinatorMetadata>, pid: Pid) -> bool {
    coordinator_metadata_mismatch_reason(metadata, pid).is_none()
}

/// ---
/// purpose: 给出 metadata 不一致的机器可读原因，而不是只给一个布尔
/// params:
///   metadata: 已读出的 coordinator.json；None 时原因为 MetadataMissing
///   pid: 实际观测到的 daemon pid
/// returns: 第一个不匹配项对应的原因；全部一致时为 None。先判 pid/协议/schema 这组线协议字段，再判二进制身份
/// ---
pub fn coordinator_metadata_mismatch_reason(
    metadata: Option<&CoordinatorMetadata>,
    pid: Pid,
) -> Option<CoordinatorMetadataMismatchReason> {
    let identity = current_coordinator_binary_identity();
    coordinator_metadata_mismatch_reason_with_identity(metadata, pid, &identity)
}

fn coordinator_metadata_mismatch_reason_with_identity(
    metadata: Option<&CoordinatorMetadata>,
    pid: Pid,
    identity: &CoordinatorBinaryIdentity,
) -> Option<CoordinatorMetadataMismatchReason> {
    coordinator_wire_metadata_mismatch_reason(metadata, pid)
        .or_else(|| coordinator_binary_identity_mismatch_reason(metadata, identity))
}

pub(super) fn coordinator_wire_metadata_mismatch_reason(
    metadata: Option<&CoordinatorMetadata>,
    pid: Pid,
) -> Option<CoordinatorMetadataMismatchReason> {
    let Some(metadata) = metadata else {
        return Some(CoordinatorMetadataMismatchReason::MetadataMissing);
    };
    if metadata.pid != pid {
        return Some(CoordinatorMetadataMismatchReason::PidMismatch);
    }
    if metadata.protocol_version != PROTOCOL_VERSION {
        return Some(CoordinatorMetadataMismatchReason::ProtocolVersionMismatch);
    }
    if metadata.message_store_schema_version != crate::db::schema::SCHEMA_VERSION {
        return Some(CoordinatorMetadataMismatchReason::MessageStoreSchemaVersionMismatch);
    }
    None
}

pub(super) fn coordinator_binary_identity_mismatch_reason(
    metadata: Option<&CoordinatorMetadata>,
    identity: &CoordinatorBinaryIdentity,
) -> Option<CoordinatorMetadataMismatchReason> {
    let Some(metadata) = metadata else {
        return Some(CoordinatorMetadataMismatchReason::MetadataMissing);
    };
    let Some(binary_version) = metadata
        .binary_version
        .as_deref()
        .filter(|value| !value.is_empty())
    else {
        return Some(CoordinatorMetadataMismatchReason::BinaryIdentityMissing);
    };
    let Some(binary_path) = metadata
        .binary_path
        .as_deref()
        .filter(|value| !value.is_empty())
    else {
        return Some(CoordinatorMetadataMismatchReason::BinaryIdentityMissing);
    };
    if binary_version != identity.binary_version {
        return Some(CoordinatorMetadataMismatchReason::BinaryVersionMismatch);
    }
    if !binary_path_matches_current_identity(binary_path, &identity.binary_path) {
        return Some(CoordinatorMetadataMismatchReason::BinaryPathMismatch);
    }
    None
}

pub(super) fn coordinator_binary_identity_relation(
    metadata: Option<&CoordinatorMetadata>,
    identity: &CoordinatorBinaryIdentity,
) -> CoordinatorBinaryIdentityRelation {
    let Some(metadata) = metadata else {
        return CoordinatorBinaryIdentityRelation::Unknown;
    };
    let Some(daemon_version) = metadata
        .binary_version
        .as_deref()
        .filter(|value| !value.is_empty())
    else {
        return CoordinatorBinaryIdentityRelation::Unknown;
    };
    match compare_version_strings(daemon_version, &identity.binary_version) {
        Some(std::cmp::Ordering::Greater) => {
            return CoordinatorBinaryIdentityRelation::DaemonNewerThanCaller;
        }
        Some(std::cmp::Ordering::Less) => {
            return CoordinatorBinaryIdentityRelation::CallerNewerThanDaemon;
        }
        Some(std::cmp::Ordering::Equal) => {}
        None => return CoordinatorBinaryIdentityRelation::Unknown,
    }
    let Some(daemon_path) = metadata
        .binary_path
        .as_deref()
        .filter(|value| !value.is_empty())
    else {
        return CoordinatorBinaryIdentityRelation::Unknown;
    };
    if binary_path_matches_current_identity(daemon_path, &identity.binary_path) {
        CoordinatorBinaryIdentityRelation::Same
    } else {
        CoordinatorBinaryIdentityRelation::SameVersionPathMismatch
    }
}

fn compare_version_strings(left: &str, right: &str) -> Option<std::cmp::Ordering> {
    let left = parse_numeric_version(left)?;
    let right = parse_numeric_version(right)?;
    Some(left.cmp(&right))
}

fn parse_numeric_version(value: &str) -> Option<Vec<u64>> {
    if value.is_empty() {
        return None;
    }
    value
        .split('.')
        .map(|part| part.parse::<u64>().ok())
        .collect()
}

fn binary_path_matches_current_identity(metadata_path: &str, identity_path: &str) -> bool {
    if metadata_path == identity_path {
        return true;
    }
    test_harness_binary_path_matches(metadata_path)
}

/// Test harness escape hatch for integration tests whose process identity is the
/// test binary while fixture metadata intentionally points at the built CLI.
/// Production must not infer this from path shape; callers must set the
/// `TEAM_AGENT_TEST_HARNESS_BINARY_PATH_MATCH` env explicitly to either the
/// expected binary path or the target directory containing `team-agent`.
fn test_harness_binary_path_matches(metadata_path: &str) -> bool {
    let Ok(path) = std::env::var("TEAM_AGENT_TEST_HARNESS_BINARY_PATH_MATCH") else {
        return false;
    };
    let path = PathBuf::from(path);
    path_matches(metadata_path, &path)
        || path_matches(metadata_path, &path.join("team-agent"))
        || path
            .parent()
            .is_some_and(|parent| path_matches(metadata_path, &parent.join("team-agent")))
}

fn path_matches(metadata_path: &str, path: &Path) -> bool {
    path.to_string_lossy() == metadata_path
        || path
            .canonicalize()
            .ok()
            .is_some_and(|path| path.to_string_lossy() == metadata_path)
}
