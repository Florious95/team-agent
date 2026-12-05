//! ---
//! purpose: 从 spec 里的一个 agent 定义，编译出 worker 启动所需的系统提示词
//! contract:
//!   provides:
//!     - name: WorkerCommandAgent
//!       what: 从 YAML 或 JSON 读出的单 agent 命令上下文
//!     - name: compile_worker_system_prompt
//!       what: 按身份、runtime 契约、通信模式、角色正文拼系统提示词
//!   depends:
//!     - crate::communication_mode
//! boundary:
//!   - 只产出字符串，不 spawn 进程、不写盘
//!   - bypass 只认 agent 自身声明，不从 team/runtime/leader argv 继承
//!   - provider 没有 bypass argv 定义时报错，不静默降级
//! maturity: wired
//! ---
use std::path::Path;

use crate::communication_mode::CommunicationMode;
use crate::lifecycle::types::LifecycleError;
use crate::model::enums::Provider;

const RUNTIME_CONTRACT_SECTION: &str = r#"# Team Agent Teammate Runtime Contract

You are a Team Agent teammate; leader cannot see terminal output.
All communication must go through Team Agent MCP tools.

## Communication:

- Teammate: {send_message}(to='<agent_id>', content='...')
- Broadcast: {send_message}(to='*', content='...')
- Optional roster/status: {get_team_status} — use only when useful; it is not a communication or completion prerequisite.

Use {send_message} exclusively for findings, progress, questions, and completion updates. Lifecycle management uses the operator CLI. When your leader requests it, you are authorized to start and stop your OWN descendant sub-teams from your terminal: `team-agent start AGENT --team <NAME>` and `team-agent stop --team <NAME>`. This does not authorize stopping your own seat, your parent team, or unrelated teams; those require separate authorization.

## Rules:

- Do not pass sender, task_id, or schema_version — MCP fills them.
- Do not reply to pure ACKs, greetings, or unchanged status notices (such as "paused" or "waiting"); after reporting a blocker once or completing a task, remain silent until a new actionable instruction arrives.
- On 500/529/rate limits, retry only after 1-2 minutes."#;

pub(crate) struct WorkerCommandAgent {
    id: Option<String>,
    provider: Provider,
    role: Option<String>,
    system_prompt_inline: Option<String>,
    system_prompt_file: Option<String>,
    communication_mode: CommunicationMode,
}

impl WorkerCommandAgent {
    /// ---
    /// purpose: 从 spec 的 YAML agent 节点读出命令上下文
    /// params:
    ///   agent: 单个 agent 的 YAML 节点
    ///   fallback_id: agent 节点没写 id 时的兜底 id
    ///   provider: 已解析的 provider
    /// returns: 填好的 WorkerCommandAgent
    /// errors: communication_mode 取值非法时返回 LifecycleError
    /// contract_id: lifecycle.worker_command_agent.from_source
    /// ---
    pub(crate) fn from_yaml(
        agent: &crate::model::yaml::Value,
        fallback_id: Option<&str>,
        provider: Provider,
    ) -> Result<Self, LifecycleError> {
        let system_prompt = agent.get("system_prompt");
        Ok(Self {
            id: agent
                .get("id")
                .and_then(crate::model::yaml::Value::as_str)
                .or(fallback_id)
                .map(str::to_string),
            provider,
            role: agent
                .get("role")
                .and_then(crate::model::yaml::Value::as_str)
                .map(str::to_string),
            system_prompt_inline: system_prompt
                .and_then(|prompt| prompt.get("inline"))
                .and_then(crate::model::yaml::Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_string),
            system_prompt_file: system_prompt
                .and_then(|prompt| prompt.get("file"))
                .filter(|value| value.is_truthy())
                .and_then(crate::model::yaml::Value::as_str)
                .map(str::to_string),
            communication_mode: communication_mode(
                agent
                    .get("communication_mode")
                    .and_then(crate::model::yaml::Value::as_str),
            )?,
        })
    }

    /// ---
    /// purpose: 从 runtime state 的 JSON agent 节点读出命令上下文
    /// params:
    ///   agent: 单个 agent 的 JSON 节点
    ///   fallback_id: agent 节点没写 id 时的兜底 id
    ///   provider: 已解析的 provider
    /// returns: 填好的 WorkerCommandAgent
    /// errors: communication_mode 取值非法时返回 LifecycleError
    /// contract_id: lifecycle.worker_command_agent.from_source
    /// ---
    pub(crate) fn from_json(
        agent: &serde_json::Value,
        fallback_id: Option<&str>,
        provider: Provider,
    ) -> Result<Self, LifecycleError> {
        let system_prompt = agent.get("system_prompt");
        Ok(Self {
            id: agent
                .get("id")
                .and_then(serde_json::Value::as_str)
                .or(fallback_id)
                .map(str::to_string),
            provider,
            role: agent
                .get("role")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string),
            system_prompt_inline: system_prompt
                .and_then(|prompt| prompt.get("inline"))
                .and_then(serde_json::Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_string),
            system_prompt_file: system_prompt
                .and_then(|prompt| prompt.get("file"))
                .and_then(serde_json::Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_string),
            communication_mode: communication_mode(
                agent
                    .get("communication_mode")
                    .and_then(serde_json::Value::as_str),
            )?,
        })
    }
}

/// ---
/// purpose: 拼出 worker 的系统提示词，身份段必须排在最前
/// returns: 各段以空行分隔的提示词，空段被丢弃
/// errors: 角色正文读取失败或权限解析失败时返回 LifecycleError
/// ---
pub(crate) fn compile_worker_system_prompt(
    agent: &WorkerCommandAgent,
) -> Result<String, LifecycleError> {
    // Python prompt.py:39 — chunks = [identity, TEAMMATE_SYSTEM_PROMPT, ...]: the worker
    // identity line anchors the very first section (live Python worker argv confirms).
    // C-1 cr verdict / B2 灵魂件 — identity 必须 FIRST(MUST-4 行为层守:空白上下文问
    // "你是谁"必须先答 Team Agent worker 身份)。runtime contract 跟后。
    let send_message = mcp_tool_name(agent.provider, "team_orchestrator", "send_message");
    let get_team_status = format!(
        "{}()",
        mcp_tool_name(agent.provider, "team_orchestrator", "get_team_status")
    );
    let runtime_contract = runtime_contract_section(&send_message, &get_team_status);
    let communication_contract = agent.communication_mode.runtime_contract(&send_message);
    let chunks = [
        identity_section(agent),
        runtime_contract,
        communication_contract,
        role_body(agent)?,
    ];
    Ok(chunks
        .into_iter()
        .filter(|chunk| !chunk.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n"))
}

pub(crate) fn compile_pi_leader_system_prompt() -> String {
    let contract = r#"You are the Team Agent leader for this workspace. Coordinate work through the existing Team Agent MCP server.

The logical operations are send_message, report_result and get_team_status. The Team-owned Pi extension supplies the actual native/proxy tool names in the MCP wire binding before a run. Use that binding, not guessed tool names.

Do not pass sender, task_id or schema_version. Do not invent a second team protocol or assume that MCP registration proves a call has returned."#;
    format!("{}\n\n{contract}", crate::leader::prompt::OPERATING_PREAMBLE)
}

/// Provider-facing MCP tool name. Only verified call forms are filled in.
/// Unverified providers keep the historical dotted spelling.
fn mcp_tool_name(provider: Provider, server: &str, tool: &str) -> String {
    match provider {
        Provider::Claude | Provider::ClaudeCode => format!("mcp__{server}__{tool}"),
        Provider::Grok => format!("{server}__{tool}"),
        // Pi's owned extension binds these logical operations to the observed MCP call surface.
        Provider::Pi => tool.to_string(),
        // Codex / Copilot / GeminiCli / Fake: 未验证，沿用现状点号。
        Provider::Codex
        | Provider::Copilot
        | Provider::GeminiCli
        | Provider::Fake => format!("{server}.{tool}"),
    }
}

pub(crate) fn runtime_contract_section(send_message: &str, get_team_status: &str) -> String {
    RUNTIME_CONTRACT_SECTION
        .replace("{send_message}", send_message)
        .replace("{get_team_status}", get_team_status)
}

fn communication_mode(value: Option<&str>) -> Result<CommunicationMode, LifecycleError> {
    let Some(value) = value else {
        return Ok(CommunicationMode::default());
    };
    CommunicationMode::parse(value)
        .ok_or_else(|| LifecycleError::Compile(format!("unknown communication_mode {value:?}")))
}

fn identity_section(agent: &WorkerCommandAgent) -> String {
    worker_identity_section(
        agent.id.as_deref().unwrap_or("unknown"),
        agent.role.as_deref().unwrap_or("developer"),
    )
}

pub(crate) fn worker_identity_section(id: &str, role: &str) -> String {
    format!(
        "You are Team Agent worker `{id}` with role `{role}`. When asked about your role or identity, answer with this Team Agent worker identity first, not only the generic provider product identity."
    )
}

fn role_body(agent: &WorkerCommandAgent) -> Result<String, LifecycleError> {
    let mut chunks = Vec::new();
    if let Some(inline) = &agent.system_prompt_inline {
        chunks.push(inline.clone());
    }
    if let Some(path) = &agent.system_prompt_file {
        let body = std::fs::read_to_string(Path::new(path))
            .map_err(|e| LifecycleError::Compile(format!("read system_prompt.file {path}: {e}")))?;
        if !body.is_empty() {
            chunks.push(body);
        }
    }
    Ok(chunks.join("\n\n"))
}

#[cfg(test)]
mod tests {
    //! Spawned-teammate prompt contract (wiki L2 "a spawned teammate receives its
    //! identity and communication contract as its system prompt", ruling 2026-12-05):
    //! the prompt opens with exactly three sentences joined by single spaces, then
    //! the role body after one blank line. Expected bytes are written out here.
    use super::*;

    const S1_TAIL: &str =
        "a teammate in a persistent team, not a disposable sub-agent; teammates see and review your work.";
    const S3: &str = "Reply only to actionable requests or task messages, never to pure ACKs, and go silent only after reporting.";

    fn names(provider: Provider) -> (&'static str, &'static str) {
        match provider {
            Provider::Claude | Provider::ClaudeCode => (
                "mcp__team_orchestrator__send_message",
                "mcp__team_orchestrator__get_team_status",
            ),
            Provider::Grok => (
                "team_orchestrator__send_message",
                "team_orchestrator__get_team_status",
            ),
            Provider::Pi => ("send_message", "get_team_status"),
            Provider::Codex | Provider::Copilot | Provider::GeminiCli | Provider::Fake => (
                "team_orchestrator.send_message",
                "team_orchestrator.get_team_status",
            ),
        }
    }

    fn core(id: &str, role: &str, provider: Provider, mode: CommunicationMode) -> String {
        let (send, status) = names(provider);
        let s2 = match mode {
            CommunicationMode::LeaderCentric => format!(
                "Terminal output is never delivered: before ending any actionable task or when blocked, report the outcome with {send}(to='leader', content='...') (peers: to='<agent_id>' or '*'; optional: {status}())."
            ),
            CommunicationMode::Orchestrated => format!(
                "Terminal output is never delivered: before ending any actionable task or when blocked, report the outcome with {send}(content='...') on the task's declared channel (optional: {status}())."
            ),
        };
        format!("You are Team Agent worker `{id}` (role `{role}`), {S1_TAIL} {s2} {S3}")
    }

    fn agent(json: serde_json::Value, provider: Provider) -> WorkerCommandAgent {
        WorkerCommandAgent::from_json(&json, None, provider).unwrap()
    }

    // Census-protected name (stage3_test_census.tsv); body re-ruled 2026-12-05 (prompt-slim).
    #[test]
    fn system_prompt_uses_identity_then_runtime_contract_python_order() {
        let prompt = compile_worker_system_prompt(&agent(
            serde_json::json!({
                "id": "coder",
                "role": "Runtime Developer",
                "system_prompt": {"inline": "Implement the assigned slice."},
            }),
            Provider::Codex,
        ))
        .unwrap();
        let expected = format!(
            "{}\n\nImplement the assigned slice.",
            core("coder", "Runtime Developer", Provider::Codex, CommunicationMode::LeaderCentric)
        );
        assert_eq!(
            prompt, expected,
            "spawned-teammate L2 State/Branches: the prompt is the three-sentence teammate core, one blank line, then the role body"
        );
    }

    #[test]
    fn output_contract_metadata_does_not_add_completion_instructions() {
        let json = serde_json::json!({
            "id": "worker",
            "output_contract": { "format": "result_envelope_v1" },
        });
        let yaml = crate::model::yaml::loads(
            "id: worker\noutput_contract:\n  format: result_envelope_v1\n",
        )
        .unwrap();
        let expected = core("worker", "developer", Provider::Codex, CommunicationMode::LeaderCentric);
        for agent in [
            WorkerCommandAgent::from_json(&json, None, Provider::Codex).unwrap(),
            WorkerCommandAgent::from_yaml(&yaml, None, Provider::Codex).unwrap(),
        ] {
            let prompt = compile_worker_system_prompt(&agent).unwrap();
            assert!(!prompt.contains("report_result"), "spawned-teammate L2 Boundary: never report_result");
            assert_eq!(
                prompt, expected,
                "spawned-teammate L2: an empty body adds nothing, so the prompt is the core alone; output metadata adds no text"
            );
        }
    }

    // Census-protected name (stage3_test_census.tsv); body re-ruled 2026-12-05 (prompt-slim).
    #[test]
    fn all_provider_mode_prompts_share_silence_contract_without_unconditional_replies() {
        for provider in [
            Provider::Claude,
            Provider::ClaudeCode,
            Provider::Codex,
            Provider::Copilot,
            Provider::GeminiCli,
            Provider::Grok,
            Provider::Pi,
            Provider::Fake,
        ] {
            for mode in CommunicationMode::ALL.iter().copied() {
                let prompt = compile_worker_system_prompt(&agent(
                    serde_json::json!({
                        "id": "worker",
                        "role": "developer",
                        "communication_mode": mode.as_str(),
                        "system_prompt": {"inline": "worker body"},
                    }),
                    provider,
                ))
                .unwrap();
                assert_eq!(
                    prompt,
                    format!("{}\n\nworker body", core("worker", "developer", provider, mode)),
                    "spawned-teammate L2: exact core for {provider:?}/{}",
                    mode.as_str()
                );
                for retired in [
                    "# ",
                    "## ",
                    "When asked about your role or identity",
                    "descendant sub-teams",
                    "team-agent start AGENT --team",
                    "schema_version",
                    "500/529",
                    "report_result",
                ] {
                    assert!(
                        !prompt.contains(retired),
                        "spawned-teammate L2 Boundary: no heading or retired fixed text {retired:?} for {provider:?}/{}",
                        mode.as_str()
                    );
                }
                match mode {
                    CommunicationMode::LeaderCentric => assert!(
                        !prompt.contains("declared channel"),
                        "spawned-teammate L2 Boundary: a leader_centric prompt never names a declared channel"
                    ),
                    CommunicationMode::Orchestrated => assert!(
                        !prompt.contains("to='leader'"),
                        "spawned-teammate L2 Boundary: an orchestrated prompt never names to='leader'"
                    ),
                }
            }
        }
    }
}
