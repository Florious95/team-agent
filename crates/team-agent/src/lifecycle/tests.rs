#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use super::*;
use serde_json::json;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::OnceLock;

static SEQ: AtomicU32 = AtomicU32::new(0);

/// 隔离的空 workspace。仿 sibling(event_log.rs)风格,不依赖 tempfile dev-dep。
fn temp_ws() -> PathBuf {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let ws = std::env::temp_dir().join(format!("ta_rs_lc_{}_{}", std::process::id(), n));
    std::fs::create_dir_all(&ws).unwrap();
    ws
}

pub(super) struct TestWorkspace(PathBuf);
impl TestWorkspace {
    pub(super) fn new() -> Self {
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let path = std::env::temp_dir().join(format!("ta_start_contract_{}_{}_{}", std::process::id(), stamp, SEQ.fetch_add(1, Ordering::Relaxed)));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
    pub(super) fn path(&self) -> &std::path::Path { &self.0 }
}
impl Drop for TestWorkspace {
    fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
}

/// The shipped restart classifier (`classify_restart_plan_with_resume_validation`
/// with a workspace), so unit tests exercise the same backing probes as
/// `team-agent restart`. P0-B1 R3 retired the workspace-less `#[cfg(test)]`
/// classifier, whose backing rule the shipped path never applied.
fn classify_restart_plan_at(
    workspace: &std::path::Path,
    state: &serde_json::Value,
    allow_fresh: bool,
) -> Result<crate::lifecycle::types::RestartPlan, crate::lifecycle::types::LifecycleError> {
    crate::lifecycle::restart::classify_restart_plan_with_resume_validation(
        workspace.into(),
        state,
        allow_fresh,
    )
}

/// The shipped restart classifier on a fresh, empty, isolated workspace.
fn classify_restart_plan_in_temp_workspace(
    state: &serde_json::Value,
    allow_fresh: bool,
) -> Result<crate::lifecycle::types::RestartPlan, crate::lifecycle::types::LifecycleError> {
    classify_restart_plan_at(&temp_ws(), state, allow_fresh)
}

fn aid(s: &str) -> AgentId {
    AgentId::new(s)
}
fn sess(s: &str) -> SessionName {
    SessionName(s.to_string())
}

pub(crate) fn test_binary_path() -> &'static str {
    static PATH: OnceLock<String> = OnceLock::new();
    PATH.get_or_init(|| {
        let path = if let Ok(path) = std::env::var("CARGO_BIN_EXE_team-agent") {
            path
        } else {
            let current = std::env::current_exe().expect("test executable path");
            current
            .parent()
            .and_then(|deps| deps.parent())
            .map(|target| target.join("team-agent"))
            .expect("team-agent test binary path")
            .to_string_lossy()
            .into_owned()
        };
        assert!(
            std::path::Path::new(&path).is_file(),
            "team-agent test binary does not exist: {path}; run `cargo build -p team-agent --bin team-agent` first"
        );
        path
    })
    .as_str()
}

mod acceptance_b_batch_red;
mod agent_ops;
mod b0_legacy_snapshot_nonauthority_contract;
mod b0_reader_hideone_audit_contract;
mod behavioral_diff_264_red;
mod claude_compatible_config_red;
mod claude_profile_launch_red;
mod cli_argv_routing_red;
mod clone_agent_preserves_source_tools;
mod clone_fork_copilot_perms_red;
mod communication_mode_runtime_contract_red;
mod contract_delivery_history_red;
mod copilot_provider_red;
mod core;
mod exited_carrier_counts_as_dead;
mod f032_startup_prompt_best_effort_red;
mod grok_require_explicit_model_red;
mod harvest2_a_batch_red;
mod host_cotenant_death_p0_contract;
mod issue238_codex_effort_contract;
mod issue432_reset_role_reload_red;
mod issue434_team_restart_role_config_red;
mod lane_ops;
mod launch_spawn;
mod lifecycle_lock;
mod lifecycle_rollback_red;
mod main_preserved;
mod mcp_tool_name_format_red;
mod phase_b_contracts;
mod phase_golden;
mod pi_catalog_red;
mod pi_command_red;
mod pi_compiler_red;
mod pi_dual_entry_red;
mod pi_editor_generation_gate_red;
mod pi_executable_mcp_red;
mod pi_fork_session_inheritance_red;
mod pi_lifecycle_doctor_red;
mod pi_mcp_fixed_name_red;
mod pi_native_mcp_capability_red;
mod pi_session_delivery_red;
mod quick_start_worker_readiness_red;
mod realmachine_clusters_1_6_red;
mod realmachine_residual_g1_g4_red;
mod refused_start_leaves_nothing_red;
mod restart;
mod restart_build_before_destroy_0540_contract;
mod restart_liveness_red;
mod restart_rebind_hotfix_252_red;
mod restart_session_capture_red;
mod resume_recover_red;
mod stale_team_saveconflict_contract;
mod startup_latency_contract;
mod status_credential_redaction_contract;
mod subprep_codex_trust_roundtrip_red;
mod swallow_batch4_semantics_red;
mod team_in_team_identity_scope_red;
mod team_in_team_sibling_quick_start_red;
mod team_in_team_state_scope_red;
mod team_key_path_segment_red;
mod team_key_retirement_roster_red;
mod team_key_retirement_txn_red;
mod test_isolation_escape_contract;
mod upgrade_compat_0211_red;
mod verify_rs031_window_consistency_red;
mod worker_spawn_env_red;
mod worker_prompt_slim_red;
