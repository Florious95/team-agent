//! #232 runtime MCP approval contracts.
//!
//! User-facing invariant: Team Agent may auto-approve its own low-risk MCP tools only when the
//! worker's effective approval mode mirrors a bypass/dangerous leader. Other tools and restricted
//! workers must remain blocked for the later awaiting_human_confirm notification slice.

#![allow(clippy::expect_used, clippy::panic)]

#[path = "support/hermetic.rs"]
mod hermetic_guard;
#[allow(dead_code)]
fn _hermetic_boundary_marker(_: &hermetic_guard::HermeticTestEnv) {}

#[path = "support/composite_source.rs"]
mod composite_source;
use std::path::Path;

use team_agent::provider::{
    awaiting_human_confirm_reason,
    extract_approval_prompt, get_adapter, runtime_approval_decision, ApprovalKind, AuthMode,
    Provider, RuntimeApprovalDecision, SessionId,
};

const TEAM_ORCHESTRATOR_MCP_TOOLS: [&str; 3] = [
    "send_message",
    "report_result",
    "get_team_status",
];
const CLAUDE_DANGEROUS: &str = "--dangerously-skip-permissions";
const CLAUDE_PERMISSION_MODE: &str = "--permission-mode";
const CLAUDE_PERMISSION_DEFAULT: &str = "default";

/// Ruling D6-P10 (code wins): the two communication tools, `report_result` and
/// `send_message`, are auto-approved whatever the leader's approval mode, so results and
/// messages never wait on a human; `get_team_status` follows the leader's bypass.
#[test]
fn allowlist_mcp_tool_auto_approved_by_runtime_prompt_step() {
    for tool in TEAM_ORCHESTRATOR_MCP_TOOLS {
        let capture = team_orchestrator_approval_prompt_capture(tool);
        let prompt = extract_approval_prompt("worker_a", &capture)
            .expect("fixture should be a live MCP approval prompt");
        assert_eq!(prompt.kind, ApprovalKind::McpTool);
        assert_eq!(prompt.server.as_deref(), Some("team_orchestrator"));
        assert_eq!(prompt.tool.as_deref(), Some(tool));
        assert_eq!(
            runtime_approval_decision(&prompt, true),
            RuntimeApprovalDecision::AutoApprove,
            "team_orchestrator.{tool} is auto-approved under a bypassing leader"
        );
        let restricted = if matches!(tool, "report_result" | "send_message") {
            RuntimeApprovalDecision::AutoApprove
        } else {
            RuntimeApprovalDecision::AwaitingHumanConfirm
        };
        assert_eq!(
            runtime_approval_decision(&prompt, false),
            restricted,
            "under a restricted leader, the communication tools report_result and send_message are \
             always auto-approved (results and messages never block on a human); team_orchestrator.{tool} \
             otherwise follows the leader's restriction"
        );
    }

    let all_sources = source_tree("src");
    let mut failures = Vec::new();

    let allowlist_source = allowlist_source_region(&all_sources);
    if allowlist_source.is_empty() {
        failures.push(
            "runtime MCP approval needs a named allowlist constant/function, not ad hoc tool checks"
                .to_string(),
        );
    }
    if !allowlist_source.contains("team_orchestrator") {
        failures.push(
            "runtime MCP approval allowlist must be the team_orchestrator namespace, not a per-tool subset"
                .to_string(),
        );
    }
    for required in [
        "extract_approval_prompt",
    ] {
        if !all_sources.contains(required) {
            failures.push(format!(
                "runtime approval auto-answer path must use `{required}` to choose and submit the approval"
            ));
        }
    }

    assert!(
        failures.is_empty(),
        "allowlisted MCP approval must be auto-approved and disappear:\n{}",
        failures.join("\n")
    );
}

#[test]
fn unrecognized_live_prompt_always_requires_human_confirmation() {
    let prompt = extract_approval_prompt("worker_a", "Approve?\nEnter to submit | Esc to cancel\n")
        .expect("live approval prompt");
    assert_eq!(prompt.kind, ApprovalKind::Unknown);
    for bypass in [false, true] {
        assert_eq!(awaiting_human_confirm_reason(&prompt, bypass), Some("approval_requires_human"));
        assert_eq!(runtime_approval_decision(&prompt, bypass), RuntimeApprovalDecision::AwaitingHumanConfirm);
    }
}

#[test]
fn ignore_remains_a_public_approval_decision_wire_value() {
    let wire = serde_json::json!("ignore");
    let decision: RuntimeApprovalDecision = serde_json::from_value(wire.clone()).unwrap();
    assert_eq!(decision, RuntimeApprovalDecision::Ignore);
    assert_eq!(serde_json::to_value(decision).unwrap(), wire);
}

#[test]
fn non_allowlist_mcp_tool_is_not_auto_approved_and_is_reported() {
    let capture = custom_server_approval_prompt_capture("custom_server", "write_file");
    let prompt = extract_approval_prompt("worker_a", &capture)
        .expect("fixture should be a live MCP approval prompt");
    assert_eq!(prompt.kind, ApprovalKind::McpTool);
    assert_eq!(prompt.server.as_deref(), Some("custom_server"));
    assert_eq!(prompt.tool.as_deref(), Some("write_file"));
    assert_eq!(
        runtime_approval_decision(&prompt, true),
        RuntimeApprovalDecision::AwaitingHumanConfirm,
        "custom MCP servers must not inherit leader bypass"
    );

    let all_sources = source_tree("src");
    let allowlist_source = allowlist_source_region(&all_sources);
    let mut failures = Vec::new();

    if allowlist_source.is_empty() {
        failures.push(
            "runtime MCP approval needs a named allowlist constant/function before non-allowlisted tools can be rejected"
                .to_string(),
        );
    }
    if allowlist_source.contains("custom_server") || allowlist_source.contains("write_file") {
        failures.push(
            "custom MCP servers/tools must not be in the runtime MCP auto-approval allowlist"
                .to_string(),
        );
    }
    if !all_sources.contains("tool_not_allowlisted") {
        failures.push(
            "non-allowlisted MCP tool prompts must write tool_not_allowlisted instead of pressing Enter"
                .to_string(),
        );
    }
    if !all_sources.contains("runtime_approval.blocked")
        && !all_sources.contains("awaiting_human_confirm")
        && !all_sources.contains("blocked_on_human")
    {
        failures.push(
            "non-allowlisted MCP tool prompts must remain blocked for the awaiting-human notification path"
                .to_string(),
        );
    }

    assert!(
        failures.is_empty(),
        "non-allowlisted MCP tool must not be auto-approved:\n{}",
        failures.join("\n")
    );
}

#[test]
fn leader_bypass_worker_runtime_approvals_mirror_auto_approve_scope() {
    let launch = source("src/lifecycle/launch.rs");
    // 0.4.x decoupling step 2: provider-local command builders moved to
    // src/provider/adapters/<provider>.rs. This grep guard now reads the
    // composite source (adapter.rs + every adapters/*.rs).
    // 0.5.66 bypass 单源:provider → bypass argv flag 表迁至 bypass_flags.rs
    // (product codex.rs 经 provider_bypass_flag(Codex) 真拼入 argv),故并入。
    let adapter = format!(
        "{}\n{}\n{}",
        source("src/provider/adapter.rs"),
        source_tree("src/provider/adapters"),
        source("src/provider/bypass_flags.rs"),
    );
    let all_sources = source_tree("src");
    let mut failures = Vec::new();

    if !launch.contains("effective_runtime_config") {
        failures.push(
            "worker approval mode must be derived through effective_runtime_config, not a separate runtime prompt policy"
                .to_string(),
        );
    }
    if !adapter.contains("dangerously_skip_permissions")
        || !adapter.contains("--dangerously-bypass-approvals-and-sandbox")
    {
        failures.push(
            "Codex command-shape mirror must derive bypass argv from dangerously_skip_permissions"
                .to_string(),
        );
    }
    if !all_sources.contains("DangerousApproval")
        || (!all_sources.contains("safety.enabled")
            && !all_sources.contains("effective_runtime_config"))
    {
        failures.push(
            "runtime MCP approval auto-answer must be gated by the same leader-derived safety state as worker argv"
                .to_string(),
        );
    }
    // R-M3: the `runtime_approval.command_approval_requires_human` event was emitted by the retired
    // coordinator tick. The decision itself lives in the provider approval table; its behaviour is
    // pinned by `command_approval_is_never_auto_approved_even_under_dangerous_policy`.
    if !all_sources.contains("ApprovalKind::Command => Some(\"command_approval_requires_human\")") {
        failures.push(
            "C5: command approval must always require human confirmation, even under dangerous policy"
                .to_string(),
        );
    }

    assert!(
        failures.is_empty(),
        "leader bypass/dangerous mode must mirror into worker runtime approval handling:\n{}",
        failures.join("\n")
    );
}

#[test]
fn command_approval_is_never_auto_approved_even_under_dangerous_policy() {
    let capture = command_approval_prompt_capture();
    let prompt = extract_approval_prompt("worker_a", &capture)
        .expect("fixture should be a live command approval prompt");
    assert_eq!(prompt.kind, ApprovalKind::Command);
    assert_eq!(
        prompt.command.as_deref(),
        Some("Bash(rm -rf /tmp/team-agent-danger)")
    );

    assert_eq!(
        awaiting_human_confirm_reason(&prompt, true),
        Some("command_approval_requires_human"),
        "C5: command approval is OS-impacting and must never enter the auto-approval scope, even when effective_approval_policy.enabled=true"
    );
    assert_eq!(
        runtime_approval_decision(&prompt, true),
        RuntimeApprovalDecision::AwaitingHumanConfirm,
        "C5: command approval must stay on the awaiting-human path under dangerous policy"
    );
}

#[test]
fn claude_argv_three_state_and_mutual_exclusion_cover_launch_resume_and_fork() {
    let source_session = SessionId::new("11111111-2222-4333-8444-555555555555");
    let mut failures = Vec::new();

    for provider in [Provider::Claude, Provider::ClaudeCode] {
        let adapter = get_adapter(provider);
        let disabled_launch = adapter
            .build_command_with_permissions(
                AuthMode::Subscription,
                None,
                Some("Worker"),
                Some("claude-sonnet-4-6"),
                false,
            )
            .expect("disabled Claude launch argv");
        failures.extend(claude_default_failures(
            &disabled_launch,
            &format!("{provider:?} disabled fresh launch"),
        ));

        let dangerous_launch = adapter
            .build_command_with_permissions(
                AuthMode::Subscription,
                None,
                Some("Worker"),
                Some("claude-sonnet-4-6"),
                true,
            )
            .expect("dangerous Claude launch argv");
        failures.extend(claude_dangerous_failures(
            &dangerous_launch,
            &format!("{provider:?} runtime_config --yes fresh launch"),
        ));

        let dangerous_resume = adapter
            .build_resume_command_with_context(
                Some(&source_session),
                AuthMode::Subscription,
                None,
                Some("Worker"),
                Some("claude-sonnet-4-6"),
                true,
            )
            .expect("dangerous Claude resume argv");
        failures.extend(claude_dangerous_failures(
            &dangerous_resume,
            &format!("{provider:?} dangerous restart/resume"),
        ));

        let dangerous_fork = adapter
            .fork_with_context(
                Some(&source_session),
                AuthMode::Subscription,
                None,
                Some("Worker"),
                Some("claude-sonnet-4-6"),
                true,
            )
            .expect("dangerous Claude fork argv");
        failures.extend(claude_dangerous_failures(
            &dangerous_fork,
            &format!("{provider:?} dangerous fork"),
        ));
    }

    assert!(
        failures.is_empty(),
        "C14-C16: Claude argv must mirror Codex approval parity across launch/restart/start-agent/add-agent/fork command construction:\n{}",
        failures.join("\n")
    );
}

// Effective approval data is checked on the actual launch and restarted rows in
// issue434_team_restart_role_config_red, not by looking for a helper in Rust text.

#[test]
fn worker_mcp_rpc_arguments_cannot_widen_team_scope_or_bypass_owner_gate() {
    let wire = source("src/mcp_server/wire.rs");
    let tools = source("src/mcp_server/tools.rs");
    let send_schema = source_section(&wire, "McpTool::SendMessage =>", "McpTool::ReportResult =>");
    let send_dispatch =
        source_section(&wire, "McpTool::SendMessage =>", "McpTool::ReportResult =>");
    let mut failures = Vec::new();

    for forbidden in [
        "\"scope\"",
        "\"team\"",
        "args.get(\"scope\")",
        "args.get(\"team\")",
    ] {
        if send_schema.contains(forbidden) || send_dispatch.contains(forbidden) {
            failures.push(format!(
                "C6: worker MCP send_message must not expose or honor per-call {forbidden}; scope is spawn-time TEAM_AGENT_OWNER_TEAM_ID. Public shape: .team/artifacts/232-scope-contract-shape.md"
            ));
        }
    }
    if !tools.contains("canonicalize_owner_team_id") {
        failures.push(
            "C6/C13: MCP worker tools must canonicalize spawn-time TEAM_AGENT_OWNER_TEAM_ID before accepting/rejecting calls; missing canonicalize_owner_team_id"
                .to_string(),
        );
    }
    if !tools.contains("mcp.scope_refused") {
        failures.push(
            "C6/C13: foreign team/workspace RPC override must return/emit mcp.scope_refused; missing observable mcp.scope_refused refusal"
                .to_string(),
        );
    }
    for required_payload in ["owner_team_id", "requested_team", "requested_scope"] {
        if !tools.contains(required_payload) {
            failures.push(format!(
                "C6/C13: mcp.scope_refused payload must include {required_payload} so --nocapture shows spawn owner vs requested override"
            ));
        }
    }
    if !tools.contains("station::send::execute") || !tools.contains("Authority::Seat") {
        failures.push(
            "C6/C13: MCP worker-recipient route must delegate to station::send::execute with Authority::Seat so captured scope stays authoritative"
                .to_string(),
        );
    }

    assert!(
        failures.is_empty(),
        "worker MCP scope ceiling contract failed:\n{}",
        failures.join("\n")
    );
}

/// Ruling D6-P10: a restricted leader keeps its workers' command approvals and every
/// non-communication tool blocked on a human; only report_result and send_message pass.
#[test]
fn leader_restricted_worker_runtime_approvals_stay_blocked() {
    let prompt = extract_approval_prompt("worker_a", &command_approval_prompt_capture()).unwrap();
    assert_eq!(runtime_approval_decision(&prompt, false), RuntimeApprovalDecision::AwaitingHumanConfirm);
    assert_eq!(awaiting_human_confirm_reason(&prompt, false), Some("command_approval_requires_human"));
    let status = extract_approval_prompt("worker_a", &team_orchestrator_approval_prompt_capture("get_team_status")).unwrap();
    assert_eq!(
        awaiting_human_confirm_reason(&status, false),
        Some("leader_restricted"),
        "a restricted leader keeps team_orchestrator.get_team_status blocked on a human"
    );
    for tool in ["report_result", "send_message"] {
        let communication = extract_approval_prompt("worker_a", &team_orchestrator_approval_prompt_capture(tool)).unwrap();
        assert_eq!(
            awaiting_human_confirm_reason(&communication, false),
            None,
            "team_orchestrator.{tool} is a communication tool: it is always auto-approved, even under a restricted leader"
        );
    }
    let all_sources = source_tree("src");
    let mut failures = Vec::new();

    if !all_sources.contains("--ask-for-approval")
        || !all_sources.contains("on-request")
        || !all_sources.contains("--sandbox")
    {
        failures.push(
            "restricted worker command-shape must preserve sandbox/on-request approval rather than elevating"
                .to_string(),
        );
    }
    if !all_sources.contains("runtime_approval.blocked")
        && !all_sources.contains("awaiting_human_confirm")
        && !all_sources.contains("blocked_on_human")
    {
        failures.push(
            "restricted runtime approval prompts must remain blocked for #236 awaiting_human_confirm"
                .to_string(),
        );
    }

    assert!(
        failures.is_empty(),
        "leader restricted/non-bypass workers must not be auto-elevated:\n{}",
        failures.join("\n")
    );
}

fn team_orchestrator_approval_prompt_capture(tool: &str) -> String {
    format!(
        "Allow the team_orchestrator MCP server to run tool \"{tool}\"?\n  1. Allow\n  2. Deny\nEnter to submit | Esc to cancel\n"
    )
}

fn custom_server_approval_prompt_capture(server: &str, tool: &str) -> String {
    format!(
        "Allow the {server} MCP server to run tool \"{tool}\"?\n  1. Allow\n  2. Deny\nEnter to submit | Esc to cancel\n"
    )
}

fn command_approval_prompt_capture() -> String {
    "Bash(rm -rf /tmp/team-agent-danger)\nWould you like to run the following command?\n  1. Yes\n  2. No\nEnter to submit | Esc to cancel\n".to_string()
}


fn allowlist_source_region(all_sources: &str) -> String {
    for marker in [
        "RUNTIME_MCP_APPROVAL_SERVER",
        "INTERNAL_MCP_APPROVAL_ALLOWLIST",
        "MCP_APPROVAL_ALLOWLIST",
        "allowlisted_mcp",
    ] {
        if let Some(start) = all_sources.find(marker) {
            return all_sources[start..all_sources.len().min(start + 1200)].to_string();
        }
    }
    String::new()
}

fn source(rel: &str) -> String {
    composite_source::composite_source(rel)
}

fn source_tree(rel: &str) -> String {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join(rel);
    let mut out = String::new();
    append_rs_sources(&root, &mut out);
    out
}

fn source_section(source: &str, start: &str, end: &str) -> String {
    let Some(start_idx) = source.find(start) else {
        return String::new();
    };
    let tail = &source[start_idx..];
    let end_idx = tail.find(end).unwrap_or(tail.len());
    tail[..end_idx].to_string()
}

fn has_adjacent(argv: &[String], needle: &[&str]) -> bool {
    argv.windows(needle.len())
        .any(|window| window.iter().map(String::as_str).eq(needle.iter().copied()))
}

fn claude_dangerous_failures(argv: &[String], label: &str) -> Vec<String> {
    let mut failures = Vec::new();
    if !argv.iter().any(|arg| arg == CLAUDE_DANGEROUS) {
        failures.push(format!(
            "{label}: Claude dangerous worker argv must contain {CLAUDE_DANGEROUS}; argv={argv:?}"
        ));
    }
    if has_adjacent(argv, &[CLAUDE_PERMISSION_MODE, CLAUDE_PERMISSION_DEFAULT]) {
        failures.push(format!(
            "{label}: Claude dangerous worker argv must not also contain --permission-mode default; argv={argv:?}"
        ));
    }
    failures
}

fn claude_default_failures(argv: &[String], label: &str) -> Vec<String> {
    let mut failures = Vec::new();
    if argv.iter().any(|arg| arg == CLAUDE_DANGEROUS) {
        failures.push(format!(
            "{label}: bypass flag must only be emitted when dangerously_skip_permissions is true; argv={argv:?}"
        ));
    }
    if !has_adjacent(argv, &[CLAUDE_PERMISSION_MODE, CLAUDE_PERMISSION_DEFAULT]) {
        failures.push(format!(
            "{label}: non-bypass Claude worker must use --permission-mode default; argv={argv:?}"
        ));
    }
    failures
}

fn append_rs_sources(path: &Path, out: &mut String) {
    if path.is_dir() {
        let mut entries = std::fs::read_dir(path)
            .expect("read source dir")
            .map(|entry| entry.expect("read source entry").path())
            .collect::<Vec<_>>();
        entries.sort();
        for entry in entries {
            append_rs_sources(&entry, out);
        }
        return;
    }
    if path.extension().and_then(|v| v.to_str()) == Some("rs") {
        out.push_str(&std::fs::read_to_string(path).expect("read source file"));
        out.push('\n');
    }
}
