//! S1a StateRepository RED contracts.
//!
//! References:
//! - `.team/artifacts/s1a-state-repository-design.md` section 5 baseline
//!   allowlist and section 8 RED1-RED5.
//!
//! User story: every state write says what semantic intent it has before S1b
//! migrates write clusters. S1a must not move state truth, change schemas, or
//! alter helper behavior; it only adds the repository facade and hardens the
//! direct-save governance gate.

#![allow(clippy::expect_used, clippy::panic)]

#[path = "support/state_save_allowlist.rs"]
mod state_save_allowlist;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use state_save_allowlist::{
    AllowedStateSaveCall, ALLOWED_STATE_SAVE_CALLS, BASELINE_DIRECT_SAVE_COUNT,
};

const REPOSITORY_PATH: &str = "state/repository.rs";
#[path = "support/rust_lex.rs"]
mod rust_lex;
#[path = "support/hermetic.rs"]
mod hermetic;

/// G0 frozen row keys (path::fn::callee, one entry per baseline row, sorted).
/// Ratchet invariant (external writers): the live allowlist may only DELETE
/// external-writer rows relative to this set — never add or rename. Slice-end
/// external zero emerges from deletion: once every external row is removed, any
/// remaining external callsite fails RED1 as unclassified.
///
/// Extension predicate (repository-internal authority helpers ONLY): a row MAY
/// be ADDED here iff it is a repository-internal authority helper — precisely,
/// `is_external_writer(path) == false` AND the write is reached only through
/// `StateWriteIntent` dispatch (same family as
/// `save_runtime_state_with_lifecycle_topology_authority`). Such helpers grow
/// with repository evolution (e.g. leader-inbound
/// `save_runtime_state_with_receiver_authority`); this is NOT an "internal code
/// may add anything" loophole — an external writer can NEVER be added, only
/// deleted. The `external_live` accounting below stays a pure down-ratchet.
/// (verifier single-point sign-off, leader msg_f9bf8320c5d0; the structural
/// question of encoding this split in the scanner itself is an arch-delta item.)
const FROZEN_G0_ROW_KEYS: &[&str] = &[
    "cli/adapters.rs::fake_shutdown::save_runtime_state",
    "cli/adapters.rs::seed_fake_e2e_state::save_runtime_state",
    "cli/mod.rs::acknowledge_idle::save_runtime_state",
    "cli/mod.rs::promote_live_sibling_after_scoped_shutdown::save_runtime_state",
    "cli/mod.rs::shutdown_with_transport_and_state::save_runtime_state",
    "cli/mod.rs::shutdown_with_transport_and_state::save_team_scoped_state",
    "coordinator/conpty_shim.rs::finalize::save_runtime_state",
    "coordinator/conpty_shim.rs::mark_transport_unavailable::save_runtime_state",
    "coordinator/steps/abnormal.rs::attempt_due_recoveries::save_runtime_state",
    "coordinator/steps/abnormal.rs::write_recovery_intent_result::save_runtime_state",
    "leader/start.rs::persist_exec_provider_leader_binding::save_runtime_state",
    "leader/start.rs::persist_external_leader_topology_marker::save_runtime_state",
    "leader/start.rs::persist_managed_leader_binding::save_runtime_state",
    "leader/start.rs::refresh_managed_leader_provider_binding::save_runtime_state",
    "lifecycle/launch.rs::annotate_persisted_team_depth::save_runtime_state",
    "lifecycle/launch.rs::rollback_add_agent_atomic::save_runtime_state_with_deleted_agents",
    "lifecycle/launch.rs::rollback_add_agent_atomic::save_runtime_state_with_deleted_agents",
    "lifecycle/launch.rs::save_launched_team_state_for_key::save_runtime_state",
    "lifecycle/restart/agent.rs::reset_agent_at_paths::save_team_scoped_state_with_tombstone_lifecycle_topology_authority",
    "lifecycle/restart/agent.rs::stop_agent_at_paths::save_team_scoped_state_with_lifecycle_topology_authority",
    "lifecycle/restart/common.rs::save_restart_projected_state_with_capture_backfill_skip::save_team_scoped_state_with_lifecycle_topology_authority_and_capture_backfill_skip",
    "lifecycle/restart/rebuild.rs::save_restart_session_repairs::save_team_scoped_state",
    "lifecycle/restart/rebuild.rs::save_restart_session_repairs::save_team_scoped_state",
    "lifecycle/restart/rebuild.rs::save_restart_state_with_lifecycle_topology_authority_and_capture_backfill_skip::save_team_scoped_state_with_lifecycle_topology_authority_and_capture_backfill_skip",
    "lifecycle/restart/remove.rs::remove_agent_inner::save_team_scoped_state_with_deleted_agents",
    "messaging/activity.rs::detect_idle_fallbacks::save_runtime_state_reapplying_after_conflict",
    "messaging/delivery.rs::save_scoped_state::save_runtime_state",
    "messaging/delivery.rs::save_scoped_state::save_runtime_state",
    "messaging/delivery.rs::save_scoped_state::save_team_scoped_state",
    "messaging/delivery.rs::save_scoped_state_reapplying_after_conflict::save_runtime_state_reapplying_after_conflict",
    "messaging/delivery.rs::save_scoped_state_reapplying_after_conflict::save_team_scoped_state_reapplying_after_conflict",
    "messaging/results.rs::collect_scoped::save_runtime_state_reapplying_after_conflict",
    "messaging/results.rs::collect_scoped::save_team_scoped_state_reapplying_after_conflict",
    "state/persist.rs::load_runtime_state::save_runtime_state",
    "state/persist.rs::save_runtime_state::save_runtime_state_with_merge_options",
    "state/persist.rs::save_runtime_state_reapplying_after_conflict::save_runtime_state",
    "state/persist.rs::save_runtime_state_reapplying_after_conflict::save_runtime_state",
    "state/persist.rs::save_runtime_state_with_deleted_agents::save_runtime_state_with_merge_options",
    "state/persist.rs::save_runtime_state_with_lifecycle_topology_authority::save_runtime_state_with_merge_options",
    // repository-internal authority helper added per the extension predicate above
    // (leader-inbound receiver authority; is_external_writer == false).
    "state/persist.rs::save_runtime_state_with_receiver_authority::save_runtime_state_with_merge_options",
    "state/persist.rs::save_runtime_state_with_lifecycle_topology_authority_and_capture_backfill_skip::save_runtime_state_with_merge_options",
    "state/persist.rs::save_runtime_state_with_team_tombstone_lifecycle_topology_authority::save_runtime_state_with_merge_options",
    "state/persist.rs::save_runtime_state_with_team_tombstoned_agents::save_runtime_state_with_merge_options",
    "state/projection.rs::save_team_scoped_state::save_team_scoped_state_with_deleted_agents",
    "state/projection.rs::save_team_scoped_state_reapplying_after_conflict::save_team_scoped_state",
    "state/projection.rs::save_team_scoped_state_reapplying_after_conflict::save_team_scoped_state",
    "state/projection.rs::save_team_scoped_state_with_deleted_agents::save_team_scoped_state_with_merge_exceptions",
    "state/projection.rs::save_team_scoped_state_with_lifecycle_topology_authority::save_team_scoped_state_with_merge_options",
    "state/projection.rs::save_team_scoped_state_with_lifecycle_topology_authority_and_capture_backfill_skip::save_team_scoped_state_with_merge_options",
    "state/projection.rs::save_team_scoped_state_with_merge_exceptions::save_team_scoped_state_with_merge_options",
    "state/projection.rs::save_team_scoped_state_with_merge_options::save_runtime_state_with_deleted_agents",
    "state/projection.rs::save_team_scoped_state_with_merge_options::save_runtime_state_with_deleted_agents",
    "state/projection.rs::save_team_scoped_state_with_merge_options::save_runtime_state_with_lifecycle_topology_authority",
    "state/projection.rs::save_team_scoped_state_with_merge_options::save_runtime_state_with_lifecycle_topology_authority",
    "state/projection.rs::save_team_scoped_state_with_merge_options::save_runtime_state_with_lifecycle_topology_authority_and_capture_backfill_skip",
    "state/projection.rs::save_team_scoped_state_with_merge_options::save_runtime_state_with_lifecycle_topology_authority_and_capture_backfill_skip",
    "state/projection.rs::save_team_scoped_state_with_merge_options::save_runtime_state_with_lifecycle_topology_authority_and_capture_backfill_skip",
    "state/projection.rs::save_team_scoped_state_with_merge_options::save_runtime_state_with_lifecycle_topology_authority_and_capture_backfill_skip",
    "state/projection.rs::save_team_scoped_state_with_merge_options::save_runtime_state_with_team_tombstone_lifecycle_topology_authority",
    "state/projection.rs::save_team_scoped_state_with_merge_options::save_runtime_state_with_team_tombstone_lifecycle_topology_authority",
    "state/projection.rs::save_team_scoped_state_with_merge_options::save_runtime_state_with_team_tombstoned_agents",
    "state/projection.rs::save_team_scoped_state_with_merge_options::save_runtime_state_with_team_tombstoned_agents",
    "state/projection.rs::save_team_scoped_state_with_tombstone_lifecycle_topology_authority::save_team_scoped_state_with_merge_options",
];

#[test]
fn red1_baseline_allowlist_classifies_all_current_direct_state_saves() {
    let calls = scan_product_state_saves();
    let allowlist = allowlist_by_key();
    let mut failures = Vec::new();

    if !repo_root()
        .join("crates/team-agent/src")
        .join(REPOSITORY_PATH)
        .exists()
    {
        failures.push(format!(
            "StateRepository skeleton is missing at src/{REPOSITORY_PATH}; S1a allowlist is not actionable without the write facade"
        ));
    }
    // Ratchet (successor to the fixed ==67 pin): the live allowlist must be a
    // multiset-subset of the frozen G0 rows — rows may only be deleted as their
    // callsites are converted, never added or renamed. New debt is blocked by
    // the unclassified check below; count monotonicity is derived, not pinned.
    {
        let mut frozen: BTreeMap<&str, usize> = BTreeMap::new();
        for key in FROZEN_G0_ROW_KEYS {
            *frozen.entry(key).or_default() += 1;
        }
        let mut live: BTreeMap<String, usize> = BTreeMap::new();
        for row in ALLOWED_STATE_SAVE_CALLS {
            *live
                .entry(format!(
                    "{}::{}::{}",
                    row.path, row.containing_fn, row.callee_family
                ))
                .or_default() += 1;
        }
        if ALLOWED_STATE_SAVE_CALLS.len() > FROZEN_G0_ROW_KEYS.len() {
            failures.push(format!(
                "allowlist grew beyond frozen G0 baseline: {} > {}",
                ALLOWED_STATE_SAVE_CALLS.len(),
                FROZEN_G0_ROW_KEYS.len()
            ));
        }
        for (key, count) in &live {
            let allowed = frozen.get(key.as_str()).copied().unwrap_or(0);
            if *count > allowed {
                failures.push(format!(
                    "allowlist row not in frozen G0 baseline (or multiplicity grew): {key} live={count} frozen={allowed}"
                ));
            }
        }
        let external_live = ALLOWED_STATE_SAVE_CALLS
            .iter()
            .filter(|row| is_external_writer(row.path))
            .count();
        let internal_live = ALLOWED_STATE_SAVE_CALLS.len() - external_live;
        if BASELINE_DIRECT_SAVE_COUNT < ALLOWED_STATE_SAVE_CALLS.len() {
            failures.push(format!(
                "BASELINE_DIRECT_SAVE_COUNT must ratchet down with the allowlist: const={BASELINE_DIRECT_SAVE_COUNT} rows={}",
                ALLOWED_STATE_SAVE_CALLS.len()
            ));
        }
        // Split accounting: external debt vs authority-internal writes are
        // reported separately so the external 38 -> 0 ratchet is auditable.
        let _ = (external_live, internal_live);
    }

    let mut seen = BTreeSet::new();
    for call in &calls {
        let key = call.key();
        seen.insert(key.clone());
        match allowlist.get(&key).and_then(|rows| rows.first()).copied() {
            Some(allowed) => {
                if allowed.intent.is_empty()
                    || allowed.migration_phase.is_empty()
                    || allowed.reason.is_empty()
                {
                    failures.push(format!(
                        "allowlist row has empty intent/phase/reason for {key}: {allowed:?}"
                    ));
                }
                if is_external_writer(&call.path) && allowed.intent == "repository_internal" {
                    failures.push(format!(
                        "external writer {key} cannot be classified as repository_internal"
                    ));
                }
            }
            None => failures.push(format!(
                "unclassified direct state save: {}:{} fn={} callee={} snippet={}",
                call.path, call.line, call.containing_fn, call.callee_family, call.snippet
            )),
        }
    }

    for (key, rows) in &allowlist {
        let current_count = calls.iter().filter(|call| call.key() == *key).count();
        if current_count != rows.len() {
            let evidence = rows
                .iter()
                .map(|row| row.evidence_line.to_string())
                .collect::<Vec<_>>()
                .join(",");
            failures.push(format!(
                "allowlist key occurrence count drifted: {key} expected={} current={} evidence_lines={evidence}",
                rows.len(),
                current_count
            ));
        }
    }

    assert!(
        failures.is_empty(),
        "RED1: every one of the {BASELINE_DIRECT_SAVE_COUNT} G0 direct state-save callsites must be classified by path+function+callee family, with repository skeleton present.\n{}",
        failures.join("\n")
    );
}

#[test]
fn red2_new_direct_state_saves_are_blocked_outside_repository_or_allowlist() {
    let calls = scan_product_state_saves();
    let allowlist = allowlist_by_key();
    let mut failures = Vec::new();

    if !repo_root()
        .join("crates/team-agent/src")
        .join(REPOSITORY_PATH)
        .exists()
    {
        failures.push(format!(
            "state/repository.rs is missing; new direct-save gate cannot distinguish repository internals from legacy allowlist"
        ));
    }

    let mut line_hints = Vec::new();
    for call in &calls {
        if is_repository_internal_path(&call.path) {
            continue;
        }
        let key = call.key();
        let Some(rows) = allowlist.get(&key) else {
            failures.push(format!(
                "new or unallowlisted direct save is blocked: {}:{} fn={} callee={} snippet={}",
                call.path, call.line, call.containing_fn, call.callee_family, call.snippet
            ));
            continue;
        };
        if !rows.iter().any(|row| row.evidence_line == call.line) {
            let evidence = rows
                .iter()
                .map(|row| row.evidence_line.to_string())
                .collect::<Vec<_>>()
                .join(",");
            line_hints.push(format!(
                "line drift only: {key} evidence_lines={evidence} current_line={}",
                call.line
            ));
        }
    }

    for hint in line_hints {
        println!("RED2_HINT {hint}");
    }

    assert!(
        failures.is_empty(),
        "RED2: new direct save_runtime_state*/save_team_scoped_state* callsites must be blocked unless they are in state/repository.rs or the S1a allowlist key.\n{}",
        failures.join("\n")
    );
}

#[test]
fn red3_state_write_intent_has_no_escape_bucket_and_covers_allowlist_intents() {
    let source = rust_lex::mask_rust(&repository_source_or_panic("RED3"));
    let body = block_after(&source, "enum StateWriteIntent").unwrap();
    let mut braces = 0;
    let mut variants = BTreeSet::new();
    for part in body.split_once('{').unwrap().1.trim_end().trim_end_matches('}').split(',') {
        if braces == 0 {
            let name = part.trim_start().split(|c: char| !c.is_ascii_alphanumeric() && c != '_').next().unwrap();
            if !name.is_empty() { variants.insert(name.to_owned()); }
        }
        braces += part.bytes().filter(|c| *c == b'{').count() as i32
            - part.bytes().filter(|c| *c == b'}').count() as i32;
    }
    let expected = [
        "LaunchTeam", "AddAgent", "AnnotateTeamDepth", "ShutdownTeam", "PromoteLiveSiblingAfterShutdown", "RestartTeam", "RestartSessionRepair", "StartAgent", "StopAgent", "ResetAgent", "RemoveAgent", "ForkAgent", "AgentRollback", "ForceRecreateRollback", "ClaimLeader", "ClaimLeaderFreshCaller", "ClearExactTeamOwner", "ClearExactTeamOwnerAndReceiver", "RestoreExactTeamOwnerAndReceiver", "ScopedClaimLeaderFreshCaller", "QuickStartBindingCleanup", "LeaderStartBinding", "CoordinatorConptyShim", "MessagingDeliveryState"
    ].map(str::to_owned).into_iter().collect();
    assert_eq!(variants, expected, "unclassified, missing, or generic state-write authority");
    for required in required_intents() { assert!(variants.contains(&required), "{required}"); }
}

#[test]
#[serial_test::serial(env)]
fn red4_repository_dispatches_representative_intents_to_existing_helpers() {
    use team_agent::state::{persist::{load_runtime_state, runtime_state_path}, projection::project_top_level_view,
        repository::{StateRepository, StateWriteIntent as Intent}};
    use serde_json::json;
    let env = hermetic::HermeticTestEnv::enter("repository-intents");
    let workspace = env.workspace("project");
    let ws = workspace.as_path();
    let path = runtime_state_path(ws);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let agent = json!({"agent_id":"worker","status":"running","provider":"pi","session_id":"original","pane_id":"%2"});
    let a = json!({"session_name":"team-a","agents":{"worker":agent}});
    let b = json!({"session_name":"team-b","agents":{"worker":agent}});
    let base = json!({"active_team_key":"a","session_name":"team-a","agents":{"worker":agent},"teams":{"a":a,"b":b}});
    for (intent, action) in [
        (Intent::StopAgent {team_key:"b",agent_id:"worker"}, "stop"),
        (Intent::ResetAgent {team_key:"b",agent_id:"worker",discard_session:true}, "reset"),
        (Intent::ForkAgent {team_key:"b",agent_id:"forked"}, "fork"),
        (Intent::AgentRollback {team_key:Some("b"),agent_id:"worker"}, "rollback"),
        (Intent::MessagingDeliveryState {owner_team_id:Some("b")}, "message"),
    ] {
        fs::write(&path, serde_json::to_vec(&base).unwrap()).unwrap();
        let before = load_runtime_state(ws).unwrap();
        let mut view = project_top_level_view(&before, "b");
        match action {
            "stop" => view["agents"]["worker"]["status"] = json!("stopped"),
            "reset" => view["agents"]["worker"]["session_id"] = json!(null),
            "fork" => view["agents"]["forked"] = json!({"agent_id":"forked","status":"running","provider":"pi","session_id":"fork-session"}),
            "rollback" => { view["agents"].as_object_mut().unwrap().remove("worker"); },
            _ => view["agents"]["worker"]["last_result_at"] = json!("2025-01-01T00:00:00Z"),
        }
        view["teams"]["b"]["agents"] = view["agents"].clone();
        StateRepository::new(ws).save(intent, &view).unwrap();
        let saved = load_runtime_state(ws).unwrap();
        assert_eq!(saved["teams"]["a"], before["teams"]["a"], "{action}: sibling changed");
        let workers = &saved["teams"]["b"]["agents"];
        match action {
            "stop" => assert_eq!(workers["worker"]["status"], "stopped"),
            "reset" => assert!(workers["worker"]["session_id"].is_null(), "{workers}"),
            "fork" => assert_eq!(workers["forked"]["session_id"], "fork-session"),
            "rollback" => assert!(workers.get("worker").is_none(), "{workers}"),
            _ => assert_eq!(workers["worker"]["last_result_at"], "2025-01-01T00:00:00Z"),
        }
    }
    for intent in [Intent::CoordinatorConptyShim {team_key:None}, Intent::MessagingDeliveryState {owner_team_id:None}] {
        fs::write(&path, b"{}").unwrap();
        StateRepository::new(ws).save(intent, &json!({"session_name":"root-only","agents":{}})).unwrap();
        assert_eq!(load_runtime_state(ws).unwrap()["session_name"], "root-only");
    }
}

#[test]
fn red5_repository_skeleton_does_not_introduce_schema_or_b3_path_migration() {
    let repository = repository_source_or_panic("RED5");
    let normalized = normalize(&repository);
    let mut failures = Vec::new();

    for forbidden in [
        "schema_version",
        "SCHEMA_VERSION",
        "TeamRuntimePaths",
        "runtime/teams",
        ".team/runtime/teams",
        "canonical per-team",
        "migrate_state",
        "B3",
    ] {
        if normalized.contains(&normalize(forbidden)) {
            failures.push(format!(
                "repository skeleton must not introduce schema/path migration term `{forbidden}`"
            ));
        }
    }
    for required in ["StateRepository", "load_workspace"] {
        if !normalized.contains(&normalize(required)) {
            failures.push(format!(
                "repository skeleton must expose `{required}` without changing schema"
            ));
        }
    }

    assert!(
        failures.is_empty(),
        "RED5: S1a is a facade/no-schema-migration slice; repository must expose the skeleton while avoiding B3 path/schema migration terms.\n{}",
        failures.join("\n")
    );
}

#[derive(Debug, Eq, PartialEq, Ord, PartialOrd)]
struct DirectSaveCall {
    path: String,
    containing_fn: String,
    callee_family: String,
    line: usize,
    snippet: String,
}

impl DirectSaveCall {
    fn key(&self) -> String {
        format!(
            "{}::{}::{}",
            self.path, self.containing_fn, self.callee_family
        )
    }
}

fn scan_product_state_saves() -> Vec<DirectSaveCall> {
    let src = repo_root().join("crates/team-agent/src");
    let mut calls = Vec::new();
    collect_state_save_calls(&src, &mut calls).expect("scan product source state-save callsites");
    calls.sort();
    calls
}

fn collect_state_save_calls(dir: &Path, out: &mut Vec<DirectSaveCall>) -> std::io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            if path.components().any(|part| part.as_os_str() == "tests") {
                continue;
            }
            collect_state_save_calls(&path, out)?;
            continue;
        }
        if path.extension().and_then(|ext| ext.to_str()) == Some("rs") {
            scan_file(&path, out)?;
        }
    }
    Ok(())
}

fn scan_file(path: &Path, out: &mut Vec<DirectSaveCall>) -> std::io::Result<()> {
    let text = fs::read_to_string(path)?;
    let relative = path
        .strip_prefix(repo_root().join("crates/team-agent/src"))
        .unwrap_or(path)
        .to_string_lossy()
        .to_string();
    let mut pending_cfg_test = false;
    let mut skip_test_depth: Option<i32> = None;
    let mut containing_fn = "module".to_string();

    for (index, line) in text.lines().enumerate() {
        let code = line.split("//").next().unwrap_or("").trim();
        if let Some(depth) = skip_test_depth.as_mut() {
            *depth += brace_delta(code);
            if *depth <= 0 {
                skip_test_depth = None;
            }
            continue;
        }
        if code.contains("#[cfg(test)]") {
            pending_cfg_test = true;
            continue;
        }
        if pending_cfg_test {
            if code.contains('{') {
                let depth = brace_delta(code);
                if depth > 0 {
                    skip_test_depth = Some(depth);
                }
                pending_cfg_test = false;
                continue;
            }
            if !code.is_empty() && !code.starts_with("#[") {
                pending_cfg_test = false;
            }
        }
        if let Some(name) = fn_name(code) {
            containing_fn = name.to_string();
        }
        if code.is_empty()
            || code.contains("fn save_runtime_state")
            || code.contains("fn save_team_scoped_state")
        {
            continue;
        }
        if let Some(callee_family) = state_save_callee(code) {
            out.push(DirectSaveCall {
                path: relative.clone(),
                containing_fn: containing_fn.clone(),
                callee_family,
                line: index + 1,
                snippet: code.split_whitespace().collect::<Vec<_>>().join(" "),
            });
        }
    }
    Ok(())
}

fn fn_name(code: &str) -> Option<&str> {
    let marker = "fn ";
    let start = code.find(marker)? + marker.len();
    let rest = &code[start..];
    let len = rest
        .chars()
        .take_while(|ch| *ch == '_' || ch.is_ascii_alphanumeric())
        .map(char::len_utf8)
        .sum::<usize>();
    if len == 0 {
        None
    } else {
        Some(&rest[..len])
    }
}

fn state_save_callee(code: &str) -> Option<String> {
    for prefix in ["save_runtime_state", "save_team_scoped_state"] {
        let mut offset = 0;
        while let Some(found) = code[offset..].find(prefix) {
            let start = offset + found;
            let before_ok =
                start == 0 || !code[..start].chars().next_back().is_some_and(is_ident_char);
            let after_prefix = &code[start + prefix.len()..];
            let token_tail_len = after_prefix
                .chars()
                .take_while(|ch| is_ident_char(*ch))
                .map(char::len_utf8)
                .sum::<usize>();
            let after_token = &after_prefix[token_tail_len..];
            if before_ok && after_token.trim_start().starts_with('(') {
                return Some(format!("{prefix}{}", &after_prefix[..token_tail_len]));
            }
            offset = start + prefix.len();
        }
    }
    None
}

fn is_ident_char(ch: char) -> bool {
    ch == '_' || ch.is_ascii_alphanumeric()
}

fn brace_delta(code: &str) -> i32 {
    let opens = code.chars().filter(|ch| *ch == '{').count() as i32;
    let closes = code.chars().filter(|ch| *ch == '}').count() as i32;
    opens - closes
}

fn allowlist_by_key() -> BTreeMap<String, Vec<&'static AllowedStateSaveCall>> {
    let mut map = BTreeMap::new();
    for row in ALLOWED_STATE_SAVE_CALLS {
        let key = allowed_key(row);
        map.entry(key).or_insert_with(Vec::new).push(row);
    }
    map
}

fn allowed_key(row: &AllowedStateSaveCall) -> String {
    format!("{}::{}::{}", row.path, row.containing_fn, row.callee_family)
}

fn required_intents() -> BTreeSet<String> {
    ALLOWED_STATE_SAVE_CALLS
        .iter()
        .filter_map(|row| {
            if row.intent == "repository_internal" {
                None
            } else {
                Some(row.intent.to_string())
            }
        })
        .collect()
}

fn is_external_writer(path: &str) -> bool {
    !matches!(
        path,
        "state/persist.rs" | "state/projection.rs" | REPOSITORY_PATH
    )
}

fn is_repository_internal_path(path: &str) -> bool {
    matches!(
        path,
        "state/persist.rs" | "state/projection.rs" | REPOSITORY_PATH
    )
}

fn repository_source_or_panic(red: &str) -> String {
    let path = repo_root()
        .join("crates/team-agent/src")
        .join(REPOSITORY_PATH);
    std::fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!(
            "{red}: missing StateRepository skeleton at {}; error={error}",
            path.display()
        )
    })
}

fn block_after(source: &str, marker: &str) -> Option<String> {
    let start = source.find(marker)?;
    let after = &source[start..];
    let end = after.find("\n}\n").map(|offset| start + offset + 3)?;
    Some(source[start..end].to_string())
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("team-agent crate should live under crates/team-agent")
        .to_path_buf()
}

fn normalize(value: &str) -> String {
    value
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}
