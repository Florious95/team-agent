//! Canonical lifecycle surface: pure syntax and finite plans over existing handlers.
//! Legacy entry points keep their own defaults and receipts.
use super::*;
use crate::lifecycle::role_config::RoleConfigPatch;
use crate::model::ids::AgentId;
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

mod runtime;
#[cfg(test)]
mod dynamic;
#[cfg(test)]
mod tests;

#[cfg(test)]
#[test]
fn explicit_fresh_team_restart_preserves_frozen_legacy_route() -> crate::TestResult {
    let sandbox = tests::Sandbox::new();
    assert!(run("restart", &[], sandbox.path()).is_none());
    let args = vec!["--allow-fresh".into(), "--workspace".into(),
        sandbox.path().to_string_lossy().into_owned(), "--team".into(), "missing".into()];
    assert!(run("restart", &args, sandbox.path()).is_none());
    let mut team_args = vec!["restart".into()];
    team_args.extend(args);
    assert!(run("team", &team_args, sandbox.path()).is_some());
    assert_eq!(std::fs::read_dir(sandbox.path())?.count(), 0);
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Surface {
    Canonical,
    FrozenLegacy,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Subject {
    Team { source: Option<PathBuf> },
    Agent(AgentId),
}
use crate::lifecycle::seat_start::SessionPolicy;
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Verb {
    Start,
    Stop,
    Restart,
}
#[derive(Clone, Debug)]
pub(super) struct Intent {
    surface: Surface,
    verb: Verb,
    subject: Subject,
    workspace: PathBuf,
    pinned_workspace: bool,
    team: Option<String>,
    session: SessionPolicy,
    session_converge_deadline_ms: Option<u64>,
    dry_run: bool,
    json: bool,
    role_file: Option<PathBuf>,
    patch: RoleConfigPatch,
}
impl Intent {
    fn seat_request(&self, workspace: &Path, team: Option<&str>, agent: &AgentId) -> crate::lifecycle::seat_start::StartRequest {
        crate::lifecycle::seat_start::StartRequest {
            workspace: workspace.to_owned(), team: team.map(str::to_owned), agent: agent.clone(),
            role_file: self.role_file.clone(), patch: self.patch.clone(), session: self.session,
        }
    }
}
#[derive(Clone, Debug, Serialize)]
pub(super) struct ResolvedScope {
    workspace: PathBuf,
    team: Option<String>,
}
pub(super) use crate::lifecycle::seat_observation::SeatObservation as Observation;
#[derive(Clone, Debug)]
pub(super) enum Step {
    RestoreSpec {
        workspace: PathBuf,
        team: String,
        compiled: crate::model::yaml::Value,
    },
    CreateTeam(QuickStartArgs),
    StartAgent(StartAgentArgs),
    UnifiedStart { request: crate::lifecycle::seat_start::StartRequest, description: crate::lifecycle::seat_start::StartDescription },
    StopAgent(StopAgentArgs),
    RestartTeam(RestartArgs),
    Shutdown(ShutdownArgs),
}
impl Step {
    fn name(&self) -> &'static str {
        match self {
            Self::RestoreSpec { .. } => "restore_runtime_spec",
            Self::CreateTeam(_) => "quick_start",
            Self::StartAgent(_) => "start_agent",
            Self::UnifiedStart { .. } => "start",
            Self::StopAgent(_) => "stop_agent",
            Self::RestartTeam(_) => "restart_team",
            Self::Shutdown(_) => "shutdown",
        }
    }
    fn agent(&self) -> Option<&str> {
        match self {
            Self::StartAgent(a) => Some(&a.agent),
            Self::UnifiedStart { request, .. } => Some(request.agent.as_str()),
            Self::StopAgent(a) => Some(&a.agent),
            _ => None,
        }
    }
    fn execute(&self) -> Result<CmdResult, CliError> {
        match self {
            Self::RestoreSpec {
                workspace,
                team,
                compiled,
            } => {
                let path = crate::lifecycle::restart::restore_missing_runtime_spec(
                    workspace, team, compiled,
                )
                .map_err(|e| CliError::Runtime(e.to_string()))?;
                Ok(CmdResult::from_json(
                    json!({"ok":true,"status":"metadata_restored","spec_path":path,
                    "effects":{"native_processes":"not_attempted","native_input":"not_attempted"}}),
                    true,
                ))
            }
            Self::CreateTeam(a) => cmd_quick_start(a),
            Self::StartAgent(a) => cmd_start_agent(a),
            Self::UnifiedStart { request, .. } => cmd_start_request(request, true),
            Self::StopAgent(a) => cmd_stop_agent(a),
            Self::RestartTeam(a) => cmd_restart(a),
            Self::Shutdown(a) => cmd_shutdown(a),
        }
    }
}
#[derive(Debug)]
pub(super) struct Plan {
    intent: Intent,
    scope: ResolvedScope,
    steps: Vec<Step>,
    skipped: Vec<Value>,
    no_eligible: Option<&'static str>,
    files: Vec<(PathBuf, Vec<u8>)>,
    expected: BTreeMap<String, Value>,
    topology: Option<Value>,
}

const START_SOURCE_HELP: &str = "\n\nNo files are required for direct command-line start:\n  team-agent start reviewer --team release-review --provider pi --role \"You are a code reviewer.\"\n  team-agent send reviewer \"Review this change.\" --team release-review\nOptional --from TEAMDIR layout (three-line templates; the role ID is its filename):\nTEAM.md:\n---\nname: release-review\n---\nagents/reviewer.md:\n---\nprovider: pi\n---\nAppend role instructions after the closing ---; other fields are optional.";

pub(super) fn help(command: &str) -> String {
    let (purpose, usage, options, examples, next) = match command {
        "start" => (
            "Start a team or configure an agent’s role. Start does not send a task.",
            "[AGENT [ROLE_DEFINITION...]|./TEAMDIR] [--from TEAMDIR] [--workspace PATH] [--team NAME] [--provider PROVIDER] [--model MODEL] [--effort EFFORT] [--profile PROFILE] [--bypass true|false] [--cli-args JSON] [--role-file PATH] [--role ROLE_DEFINITION] [--session preserve|auto|fresh] [--allow-fresh] [--fresh-roster] [--dry-run] [--json]\n       --team NAME creates the team if it does not exist.",
            "--team NAME selects a team and creates it if it does not exist (for example: team-agent start reviewer --team release-review --provider pi).\n--provider PROVIDER, --model MODEL, --effort EFFORT, --profile PROFILE, --bypass true|false and --role-file PATH configure a direct agent start.\n--cli-args JSON replaces a named agent’s additional provider arguments with a JSON string array ([] clears). Arguments Team Agent manages are refused; do not put secrets here.\nUse either --role ROLE_DEFINITION or trailing role text, not both. Either defines the agent’s standing role, not a task, and overrides the body of the selected role file.\n--fresh-roster permits a new team beside one with captured sessions on the same roster.\n--from selects TEAM.md and agents/; all relative paths use the calling directory.\nAgent IDs such as reviewer.v2 stay agent IDs even when a same-named directory exists.\nTeam start preserves explicitly stopped seats; use agent start ID to reactivate one seat.\nMissing agents are created automatically (leader provider, pi if unknown; native default model; bypass=false); an uninitialized workspace uses team current.\n--role-file and explicit provider/model/effort/bypass/role/profile fields resolve one declaration; receipts identify defaulted fields.\nStopped seats may change provider with --session fresh; their identity and history are retained. Running seats refuse configuration changes or fresh sessions until stopped.\nSession defaults to preserve for existing resumable context. Contextless seats and legacy providers without resume support start fresh and report op=fresh; launch/pending metadata alone is not context. Auto permits legal fresh fallback; fresh explicitly starts a new native session. --allow-fresh cannot be combined with preserve or fresh.\n--dry-run performs no lifecycle action; final locked admission remains deferred.\nAlready running does not claim role-file synchronization or business readiness.",
            "  team-agent start --from . --dry-run --json\n  team-agent start reviewer --dry-run --json\n  team-agent start reviewer --provider cursor --model composer-2.5 --session fresh --role \"You are a code reviewer.\"\n  team-agent send reviewer \"Review this change.\"",
            "Assign the first task with team-agent send AGENT MESSAGE, then wait for pushed replies. Use team-agent status and team-agent inbox leader -n 3 only for a deliberate one-shot inspection; do not poll.",
        ),
        "stop" => (
            "Stop the selected team or one registered agent while retaining session associations.",
            "[AGENT] [--workspace PATH] [--team KEY] [--json]",
            "Without an agent, use the original team shutdown and its residual-resource checks.\nAn agent target uses the original single-agent stop.\nUse --workspace for another directory; a positional path is rejected.\nNo reset, force, role edits or automatic takeover is performed.",
            "  team-agent stop --workspace . --json\n  team-agent stop reviewer --workspace . --json",
            "Use team-agent agent start ID to reactivate a stopped seat. To intentionally discard its session, see team-agent agent reset --help.",
        ),
        "team" => (
            "Select a team lifecycle operation explicitly.",
            "<start|stop|restart|status> [OPTIONS]",
            "start [TEAMDIR] or --from TEAMDIR creates once or starts stopped members. Team start does not send a task. Assign the first task separately with team-agent send AGENT MESSAGE.\nstop delegates to the original team shutdown; status keeps the original read-only output.\nrestart defaults to --session auto and preserves explicitly stopped seats.\nLegacy bare or explicit-path restart still defaults to preserve.\n--workspace PATH and --team KEY select the team; no ambiguous directory is guessed.\n--dry-run on start/restart is read-only; native refusals never fall back to legacy.\nauto is not reset and cannot invent an unsupported fresh capability.",
            "  team-agent team start . --dry-run --json\n  team-agent team restart --workspace . --dry-run --json",
            "Use team-agent team status; only an explicit agent start clears that seat's stop intent.",
        ),
        "agent" => (
            "Select an agent lifecycle operation explicitly without guessing a team directory.",
            "<start|add|stop|restart|remove|reset|clone|fork> AGENT [OPTIONS]",
            "--workspace PATH and --team KEY select the team.\nstart (alias: add) creates, adopts or resumes a seat. Matching live seats are unchanged.\nFor start or add, --cli-args JSON replaces the additional provider arguments with a JSON string array ([] clears). Arguments Team Agent manages are refused; do not put secrets here.\nFor start or add, --role-file PATH selects a declaration. Use either --role ROLE_DEFINITION or trailing role text, not both, to define the standing role and override the file body.\nStart does not send a task. Assign the first task separately with team-agent send AGENT MESSAGE.\nrestart defaults to --session auto; --session preserve keeps the original refusal policy.\nSingle-agent restart checks roles and capabilities before stop, then uses original stop/start.\n--dry-run on start/restart is read-only; role patches are not accepted by restart.\nremove/reset/clone/fork retain their capability and confirmation flags.\nreset requires --discard-session; fork requires --as NEW_ID; --in-place is not supported.",
            "  team-agent agent start reviewer --role \"You are a code reviewer.\"\n  team-agent send reviewer \"Review this change.\"\n  team-agent agent restart reviewer --session preserve --dry-run --json",
            "Inspect team-agent status before using agent start after a partial result; an unknown replacement must not be retried blindly.",
        ),
        _ => return super::emit::command_help(Some(command)),
    };
    let source_help = if command == "start" { START_SOURCE_HELP } else { "" };
    let subteam_help = if matches!(command, "start" | "stop") {
        "\nSub-teams: A teammate can start and lead a sub-team from its own terminal via `team-agent start AGENT --team <NAME>`.\nTeardown: `team-agent stop --team <NAME>` cascades deepest-first to all recorded descendant sub-teams; unrelated teams and the calling leader remain running."
    } else { "" };
    format!("Purpose:\n{purpose}\nUsage: team-agent {command} {usage} [--node NAME]\n\nOptions:\n{options}{subteam_help}{source_help}\n{}\n\nExamples:\n{examples}\n\nNext Action:\n{next}", super::node::HELP)
}

fn usage(message: impl Into<String>) -> CliError {
    CliError::Usage(message.into())
}
fn refusal(message: impl Into<String>) -> CliError {
    CliError::Runtime(message.into())
}
fn path_syntax(value: &str) -> bool {
    super::emit::explicit_path(value)
}
fn logical_agent_id(value: &str) -> Result<AgentId, CliError> {
    if value.is_empty()
        || value.starts_with('-')
        || path_syntax(value)
        || !value
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.'))
    {
        return Err(usage("invalid agent ID"));
    }
    Ok(AgentId::new(value))
}
fn existing_path(cwd: &Path, value: &str) -> Result<PathBuf, CliError> {
    let path = Path::new(value);
    let path = if path.is_absolute() {
        path.to_owned()
    } else {
        cwd.join(path)
    };
    path.canonicalize()
        .map_err(|e| usage(format!("invalid explicit path {}: {e}", path.display())))
}
fn options(tokens: &[String]) -> (Vec<String>, BTreeMap<String, String>) {
    let mut pos = Vec::new();
    let mut flags = BTreeMap::new();
    let mut literal = false;
    for token in tokens {
        if literal {
            pos.push(token.clone());
            continue;
        }
        if token == "--" {
            literal = true;
            continue;
        }
        if let Some((key, value)) = token
            .split_once('=')
            .filter(|(key, _)| key.starts_with("--"))
        {
            flags.insert(key.to_owned(), value.to_owned());
        } else if token.starts_with("--") {
            flags.insert(token.clone(), String::new());
        } else {
            pos.push(token.clone());
        }
    }
    (pos, flags)
}

pub(super) fn canonical_start_command(command: &str) -> &str {
    match command { "add-agent" | "start-agent" => "start", other => other }
}

/// None deliberately leaves frozen legacy parsing, defaults and output untouched.
pub(super) fn run(
    command: &str,
    args: &[String],
    cwd: &Path,
) -> Option<Result<CmdResult, CliError>> {
    let command = canonical_start_command(command);
    if !matches!(command, "start" | "stop" | "restart" | "team" | "agent") {
        return None;
    }
    if command == "restart" {
        // Schema parsing is needed to distinguish a positional from a flag VALUE.
        let checked = match super::arguments::parse("intent-restart", args) {
            Ok(c) => c,
            Err(e) => return Some(Err(e)),
        };
        let (pos, flags) = options(&checked.tokens);
        let surface = if !flags.contains_key("--session")
            && !flags.contains_key("--dry-run")
            && pos.first().is_none_or(|p| path_syntax(p))
        {
            Surface::FrozenLegacy
        } else {
            Surface::Canonical
        };
        if surface == Surface::FrozenLegacy {
            return None;
        }
    }
    Some(match run_canonical(command, args, cwd) {
        Err(error) if !matches!(error, CliError::Usage(_)) => {
            // New surfaces use one effect-free refusal envelope. In particular,
            // never reparse a --role payload as an error-log workspace.
            let mut result = CmdResult::from_json(
                json!({"ok":false,"action":command,"scope":null,"phase":"planning_or_selection","error":crate::redaction::redact_external_text(&error.to_string())}),
                super::arguments::has_flag(command, args, "--json"),
            );
            if !result.as_json {
                if let CmdOutput::Json(value) = &result.output {
                    result.output = CmdOutput::Human(intent_human(value));
                }
            }
            Ok(result)
        }
        result => result,
    })
}
fn run_canonical(command: &str, args: &[String], cwd: &Path) -> Result<CmdResult, CliError> {
    let (verb, args, explicit_agent, explicit_team) = if matches!(command, "team" | "agent") {
        if args.is_empty()
            || args
                .first()
                .is_some_and(|a| matches!(a.as_str(), "--help" | "-h"))
        {
            return Ok(CmdResult::human(help(command)));
        }
        let sub = if command == "agent" && args[0] == "add" { "start" } else { args[0].as_str() };
        if command == "team" && sub == "status" {
            return super::emit::intent_alias("status", &args[1..], cwd);
        }
        if command == "agent" && matches!(sub, "remove" | "reset" | "clone" | "fork") {
            let original = match sub {
                "remove" => "remove-agent",
                "reset" => "reset-agent",
                "clone" => "clone-agent",
                _ => "fork-agent",
            };
            return super::emit::intent_alias(original, &args[1..], cwd);
        }
        (sub, &args[1..], command == "agent", command == "team")
    } else {
        (command, args, false, false)
    };
    let verb = match verb {
        "start" => Verb::Start,
        "stop" => Verb::Stop,
        "restart" => Verb::Restart,
        _ => return Err(usage("unknown team/agent operation; see --help")),
    };
    let schema = match verb {
        Verb::Start => "intent-start",
        Verb::Stop => "intent-stop",
        Verb::Restart => "intent-restart",
    };
    let checked = super::arguments::parse(schema, args)?;
    if checked.help {
        return Ok(CmdResult::human(help(command)));
    }
    let mut intent = lifecycle_intent(
        command,
        verb,
        &checked.tokens,
        cwd,
        explicit_agent,
        explicit_team,
    )?;
    // A roster, cwd or enclosing team may also pin a workspace. Only carry the
    // canonical --workspace the user supplied, before any scope redirection.
    let explicit_workspace =
        (verb == Verb::Start && checked.workspace().is_some()).then(|| intent.workspace.clone());
    if intent.verb == Verb::Start
        && matches!(intent.subject, Subject::Team { .. })
        && intent.session == SessionPolicy::Fresh
    {
        return Err(usage("--session fresh requires an explicit agent; team start preserves stopped seats"));
    }
    // Do not claim, migrate or select a recovered projection as authority to stop.
    if intent.verb == Verb::Stop && matches!(intent.subject, Subject::Team { .. }) {
        let workspace = if intent.pinned_workspace {
            intent.workspace.clone()
        } else {
            crate::model::paths::canonical_run_workspace(&intent.workspace)
                .map_err(|error| refusal(error.to_string()))?
        };
        if !crate::state::persist::runtime_state_path(&workspace).try_exists()? {
            let runtime = crate::model::paths::runtime_dir(&workspace);
            let mut records = workspace.join("team.spec.yaml").is_file();
            if runtime.is_dir() {
                for entry in std::fs::read_dir(runtime)? {
                    if entry?.path().is_dir() {
                        records = true;
                        break;
                    }
                }
            }
            if records {
                let receipt = json!({"action":"stop","ok":false,"status":"failed",
                    "killed_sessions":[],"error":"Runtime state is missing; nothing was reaped. Run team-agent doctor --gate orphans."});
                let mut result = CmdResult::from_json(receipt.clone(), intent.json);
                if !intent.json { result.output = CmdOutput::Human(intent_human(&receipt)); }
                return Ok(result);
            }
        }
    }
    let has_explicit_team = intent.team.is_some();
    if matches!(intent.subject, Subject::Agent(_)) || intent.verb == Verb::Restart {
        (intent.workspace, intent.team) = crate::state::selector::seat_input_scope(
            &intent.workspace, intent.team.as_deref(),
        )?;
    }
    // Pin the physical caller before any claim, recovery or migration. A bare
    // selector would otherwise address the last writer's root projection.
    let (caller_team, unverified_caller) = if crate::state::node_owner::caller().is_some() {
        (None, false)
    } else if !intent.pinned_workspace || crate::state::persist::runtime_state_path(&intent.workspace).is_file() {
        match crate::state::selector::lifecycle_caller_team(&intent.workspace) {
            Ok(team) => (team, false),
            Err(crate::state::StateError::TeamSelect(_)) if has_explicit_team => (None, true),
            Err(error) => return Err(error.into()),
        }
    } else {
        (None, false)
    };
    if !has_explicit_team && intent.verb == Verb::Start && caller_team.is_some()
        && crate::state::caller::resolve(&intent.workspace).is_ok_and(|caller| caller.member.is_some())
    {
        return Err(refusal("Ask the owning leader to manage this team, or start your authorized sub-team with a new --team name."));
    }
    if intent.team.is_none() {
        intent.team.clone_from(&caller_team);
    }
    if intent.verb == Verb::Stop && matches!(intent.subject, Subject::Team { .. }) && intent.team.is_none() {
        use crate::state::paths::CommandScope;
        let workspace = crate::model::paths::canonical_run_workspace(&intent.workspace)
            .map_err(|error| refusal(error.to_string()))?;
        if let CommandScope::Ambiguous(keys) = CommandScope::resolve_readonly(&workspace, None) {
            return Err(usage(format!(
                "stop: workspace has multiple alive teams ({}); pass `--team <key>` to choose one",
                keys.join(", ")
            )));
        }
    }
    if !super::arguments::has_flag(schema, args, "--fresh-roster") {
        if let Some(value) = runtime::roster_refusal(&intent, args)? {
            let mut result = CmdResult::from_json(value.clone(), intent.json);
            if !intent.json { result.output = CmdOutput::Human(intent_human(&value)); }
            return Ok(result);
        }
    }
    if let Some(value) = crate::state::node_owner::guard(&intent.workspace, intent.team.as_deref(),
        !intent.dry_run && intent.verb != Verb::Stop) {
        return Ok(CmdResult::from_json(value, intent.json));
    }
    let reply_workspace = intent.workspace.clone();
    let reply_team = intent.team.clone();
    let cursor = if intent.verb != Verb::Stop && !intent.dry_run {
        crate::state::node_owner::cursor(&reply_workspace, reply_team.as_deref())
    } else { None };
    // Planning must not mistake a creator's provisional spec or roster for a committed team.
    let _creation = match &intent.subject {
        Subject::Agent(id) if !intent.dry_run && intent.verb == Verb::Start =>
            crate::lifecycle::seat_start::creation_guard(&intent.seat_request(&intent.workspace, intent.team.as_deref(), id))
                .map_err(|error| refusal(error.to_string()))?,
        _ => None,
    };
    if !intent.dry_run && crate::state::node_owner::caller().is_none() {
        if let Ok(selected) = crate::state::selector::resolve_active_team_readonly(
            &intent.workspace, intent.team.as_deref(), crate::state::selector::SelectorMode::RuntimeOnly,
        ) {
            let target = match &intent.subject {
                Subject::Agent(id) => Some(id),
                _ => None,
            };
            let owner_gate = if intent.verb == Verb::Stop && target.is_none() {
                crate::lifecycle::launch::ensure_stop_owner_allowed_for_state
            } else { crate::lifecycle::launch::ensure_owner_allowed_for_state };
            if let Err(crate::lifecycle::LifecycleError::OwnerRefused(reason)) = owner_gate(&selected.state, target) {
                if serde_json::from_str::<Value>(&reason).ok()
                    .is_some_and(|refusal| refusal["reason"] == "team_owner_mismatch")
                    && crate::state::caller::from_state(&selected.state)
                        .is_ok_and(|caller| caller.member.is_none())
                {
                    if unverified_caller || caller_team.as_deref().is_some_and(|own| own != selected.team_key) {
                        // An explicit foreign selector grants no takeover authority.
                        return Err(refusal(reason));
                    }
                    // Reuse the endpoint-aware, non-forcing claim CAS. Planning
                    // rereads ownership and still refuses if the claim failed.
                    let _ = crate::leader::claim_leader(&selected.run_workspace, Some(&selected.team_key), false);
                }
            }
        }
    }
    #[cfg(unix)]
    if intent.verb == Verb::Restart && matches!(intent.subject, Subject::Team { .. }) {
        if let Some(mut result) = crate::contract_runtime::recovery::restart(
            &intent.workspace, intent.team.as_deref(),
            checked.tokens.iter().any(|token| token == "--allow-fresh"), intent.dry_run, intent.json,
        )? {
            if let CmdOutput::Json(value) = &mut result.output {
                crate::state::node_owner::replies(value, &reply_workspace, reply_team.as_deref(), cursor.as_deref(), true);
            }
            return Ok(append_roster_warning(result, &intent.workspace, intent.team.as_deref()));
        }
    }
    #[cfg(unix)]
    if !intent.dry_run {
        if let Ok(selected) = crate::state::selector::resolve_active_team_readonly(
            &intent.workspace, intent.team.as_deref(), crate::state::selector::SelectorMode::RuntimeOnly,
        ) {
            if let Ok(binding) = crate::contract_runtime::backend::read_binding(&selected.run_workspace, &selected.team_key) {
                crate::contract_runtime::backend::retire_inactive_siblings(&binding, &selected.state)
                    .map_err(|error| refusal(error.to_string()))?;
                if crate::contract_runtime::backend::temporary_authority(&binding) {
                    match crate::contract_runtime::backend::migrate_if_required(&selected.run_workspace, &selected.team_key) {
                        Ok(_) | Err(crate::contract_runtime::backend::BackendError::AuthorityLost { .. }) => {}
                        Err(error) => return Err(refusal(error.to_string())),
                    }
                }
            }
        }
    }
    let mut plan = runtime::plan(intent)?;
    let upgrade_workspace = plan.scope.workspace.clone();
    let upgrade = !plan.intent.dry_run && plan.no_eligible.is_none();
    if upgrade && crate::coordinator::retire_legacy_coordinator(&upgrade_workspace).map_err(CliError::Runtime)? {
        plan = runtime::plan(plan.intent)?;
    }
    #[cfg(unix)]
    if plan.intent.verb == Verb::Stop && !plan.intent.dry_run && plan.no_eligible.is_none() {
        if let Some(team) = plan.scope.team.as_deref() {
            match crate::contract_runtime::backend::migrate_if_required(&plan.scope.workspace, team) {
                Ok(true) => plan = runtime::plan(plan.intent)?,
                Ok(false) | Err(crate::contract_runtime::backend::BackendError::AuthorityLost { .. }) => {},
                Err(error) => return Err(refusal(error.to_string())),
            }
        }
    }
    let team_receipt = matches!(plan.intent.subject, Subject::Team { .. }) && plan.intent.verb != Verb::Stop;
    let executed_start = plan.intent.verb == Verb::Start && !plan.intent.dry_run;
    let concise_start = executed_start && !plan.intent.json;
    let mut result = crate::lifecycle::launch::with_start_workspace(explicit_workspace, || {
        execute_plan(plan, &mut |step| step.execute(), &mut runtime::recheck)
    })?;
    if upgrade {
        if let Err(error) = crate::coordinator::retire_legacy_coordinator(&upgrade_workspace) {
            if let CmdOutput::Json(value) = &mut result.output {
                value["ok"] = json!(false);
                value["status"] = json!("partial");
                value["upgrade_error"] = json!(error);
                value["current_state"] = json!("legacy_coordinator_not_retired");
            }
            result.exit = ExitCode::Error;
        }
    }
    if let CmdOutput::Json(value) = &mut result.output {
        crate::state::node_owner::replies(value, &reply_workspace, reply_team.as_deref(), cursor.as_deref(), true);
    }
    if executed_start && result.exit == ExitCode::Ok {
        if let CmdOutput::Json(value) = &mut result.output {
            value["task_note"] = json!(START_TASK_NOTE);
            #[cfg(unix)]
            if let Some(hint) = start_send_hint(&upgrade_workspace, value) {
                value["send_hint"] = json!(hint);
            }
        }
    }
    let team = match &result.output {
        CmdOutput::Json(value) => value.pointer("/scope/team").and_then(Value::as_str).map(str::to_owned),
        _ => None,
    };
    if concise_start {
        if let CmdOutput::Json(value) = &result.output {
            result.output = CmdOutput::Human(intent_human(value));
        }
    }
    Ok(if team_receipt { append_roster_warning(result, &upgrade_workspace, team.as_deref()) } else { result })
}

pub(super) fn append_roster_warning(mut result: CmdResult, workspace: &Path, team: Option<&str>) -> CmdResult {
    let warning = crate::state::selector::resolve_active_team_readonly(workspace, team, crate::state::selector::SelectorMode::RuntimeOnly)
        .ok().map_or(Value::Null, |s| crate::state::roster_siblings::sibling_warning(&s.run_workspace, &s.state, &s.team_key));
    if result.as_json {
        if let CmdOutput::Json(value) = &mut result.output { value["sibling_warning"] = warning; }
    } else if let Some(message) = warning["message"].as_str() {
        let text = super::emit(&result.output, false).unwrap_or_default();
        result.output = CmdOutput::Human(format!("{text}\nwarning: {message}"));
    }
    result
}

#[cfg(unix)]
fn start_send_hint(workspace: &Path, value: &Value) -> Option<String> {
    let mut started = Vec::new();
    for step in value["steps"].as_array()? {
        match step["status"].as_str() {
            Some("created" | "running") => started.extend(step["agent"].as_str()),
            Some("pending_tool_load") => {
                started.extend(step["agent_ids"].as_array()?.iter().filter_map(Value::as_str));
            }
            _ => {}
        }
    }
    if started.is_empty() { return None; }
    let team = value["scope"]["team"].as_str()?;
    let directory = crate::direct_delivery::directory(workspace, Some(team)).ok()?;
    // Only framed terminal sends wait for this launch's Pi editor generation.
    started.retain(|id| {
        let row = &directory.state["agents"][*id];
        row["status"] == "running"
            && crate::direct_delivery::pi_pane::is_pi(row)
            && !crate::structured::managed(row)
            && row["pane_id"].as_str().is_some_and(|id| !id.is_empty())
            && row["pi_editor_generation"].as_str().is_some_and(|s| !s.trim().is_empty())
    });
    (!started.is_empty()).then(|| format!("For {}, you can send now.", started.join(", ")))
}

fn intent_human(value: &Value) -> String {
    if value["reason"] == "roster_shared_with_captured_sibling" {
        let first = &value["siblings"][0];
        let seats = first["seats"].as_array().into_iter().flatten().filter_map(|s| s["agent"].as_str()).collect::<Vec<_>>();
        let mut lines = vec![format!("Blocked: roster folder {} is also the roster of team {}, whose seats {} hold captured sessions",
            first["roster"].as_str().unwrap_or(""), first["team"].as_str().unwrap_or(""), seats.join(", "))];
        lines.extend(value["next_actions"].as_array().into_iter().flatten().filter_map(Value::as_str).map(|s| format!("Next: {s}")));
        return lines.join("\n");
    }
    let action = value.get("action").and_then(Value::as_str).unwrap_or("Lifecycle");
    let status = value.get("status").and_then(Value::as_str).unwrap_or("unknown");
    let status = if status == "actions_completed" { "completed" } else { status };
    let team = value.pointer("/scope/team").and_then(Value::as_str).unwrap_or("workspace");
    let mut lines = vec![format!("{action} {team}: {status}")];
    if let Some(summary) = value.get("summary").and_then(Value::as_str) { lines.push(summary.into()); }
    let steps = value.get("steps").and_then(Value::as_array).into_iter().flatten().collect::<Vec<_>>();
    let completed = steps.iter().filter(|step| step.get("ok").and_then(Value::as_bool) == Some(true)).count();
    if !steps.is_empty() {
        lines.push(format!("{completed}/{} actions completed.", steps.len()));
    }
    lines.extend(super::emit::route_lines(value));
    if let Some(note) = value["task_note"].as_str() {
        lines.push(note.into());
    }
    if let Some(hint) = value["send_hint"].as_str() {
        lines.push(hint.into());
    }
    let binding = value["leader_bind_ok"].as_bool().or_else(|| {
        steps
            .iter()
            .find_map(|step| step["leader_bind_ok"].as_bool())
    });
    if let Some(command) = value["reply_command"].as_str() {
        lines.push("Leader: mailbox.".into());
        lines.push(format!("Replies: {command}"));
    } else if binding == Some(true) && crate::state::node_owner::caller().is_some() {
        lines.push("Leader: mailbox.".into());
    } else if let Some(bound) = binding {
        lines.push(if bound { "Leader: bound." } else { "Leader: binding pending; live replies are not attached." }.into());
    }
    if steps
        .iter()
        .any(|step| step["status"] == "pending_tool_load" || step["readiness"]["ready"] == false)
    {
        lines.push("Worker tools: unverified.".into());
    }
    if let Some(error) = value
        .get("error")
        .or_else(|| value.get("reason"))
        .and_then(Value::as_str)
        .or_else(|| {
            steps
                .iter()
                .filter(|step| step["ok"] == false)
                .find_map(|step| step["error"].as_str().or_else(|| step["reason"].as_str()))
        })
    {
        let message: String = error
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(360)
            .collect();
        lines.insert(0, format!("error: {message}"));
    }
    for blocker in value.get("blockers").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
        lines.push(format!("Blocked: {blocker}"));
    }
    let binding_action = value
        .pointer("/warnings/0/action")
        .and_then(Value::as_str)
        .filter(|_| binding == Some(false));
    if let Some(action) = binding_action
        .or_else(|| value["recovery"].as_str())
        .or_else(|| value["next_actions"][0].as_str())
        .or_else(|| {
            steps.iter().find_map(|step| {
                step["next_action"]
                    .as_str()
                    .or_else(|| step["readiness"]["next_action"].as_str())
            })
        })
    {
        lines.push(format!("Next: {action}"));
    }
    lines.join("\n")
}

fn lifecycle_intent(
    command: &str,
    verb: Verb,
    tokens: &[String],
    cwd: &Path,
    explicit_agent: bool,
    explicit_team: bool,
) -> Result<Intent, CliError> {
    let (pos, flags) = options(tokens);
    if verb == Verb::Stop && pos.first().is_some_and(|p| path_syntax(p)) {
        return Err(usage(
            "stop accepts an agent ID; select a workspace with --workspace",
        ));
    }
    let source = flags.get("--from").map(String::as_str);
    if source.is_some() && !pos.is_empty() {
        return Err(usage("--from conflicts with a positional target"));
    }
    if explicit_agent && (source.is_some() || pos.first().is_some_and(|p| path_syntax(p))) {
        return Err(usage(
            "agent operation requires an agent ID, not a team source",
        ));
    }
    if explicit_agent && pos.is_empty() {
        return Err(usage("missing agent"));
    }
    if explicit_team && verb != Verb::Start && !pos.is_empty() {
        return Err(usage(
            "team stop/restart accepts --workspace, not a positional source",
        ));
    }
    let restart_path = (verb == Verb::Restart)
        .then(|| pos.first())
        .flatten()
        .filter(|p| path_syntax(p));
    let team_source = source.or_else(|| {
        pos.first()
            .map(String::as_str)
            .filter(|p| explicit_team || (verb == Verb::Start && path_syntax(p)))
    });
    let subject = if let Some(source) = team_source {
        let source = existing_path(cwd, source)?;
        if !source.is_dir() {
            return Err(usage("team source must be an existing directory"));
        }
        Subject::Team {
            source: Some(source),
        }
    } else if restart_path.is_some() {
        Subject::Team { source: None }
    } else if let Some(id) = pos.first() {
        if verb == Verb::Restart && !explicit_agent && cwd.join(id).is_dir() {
            return Err(usage(
                "ambiguous restart target: use agent restart ID or --workspace PATH",
            ));
        }
        Subject::Agent(logical_agent_id(id)?)
    } else {
        Subject::Team { source: None }
    };
    if flags.contains_key("--fresh-roster") && matches!(subject, Subject::Agent(_)) {
        return Err(usage("--fresh-roster applies only to team start"));
    }
    let session = match flags.get("--session").map(String::as_str) {
        Some("preserve" | "fresh") if flags.contains_key("--allow-fresh") => {
            return Err(usage("--allow-fresh conflicts with explicit preserve/fresh session policy"))
        }
        Some("preserve") => SessionPolicy::Preserve,
        Some("auto") => SessionPolicy::Auto,
        Some("fresh") => SessionPolicy::Fresh,
        _ if flags.contains_key("--allow-fresh")
            || (verb == Verb::Restart
                && (command != "restart" || matches!(subject, Subject::Agent(_)))) =>
        {
            SessionPolicy::Auto
        }
        _ => SessionPolicy::Preserve,
    };
    let path_workspace = restart_path.map(|p| existing_path(cwd, p)).transpose()?;
    let workspace = match flags.get("--workspace") {
        Some(path) => existing_path(cwd, path)?,
        None => match &subject {
            Subject::Team {
                source: Some(source),
            } => super::emit::intent_source_workspace(source, cwd)?,
            _ if path_workspace.is_none()
                && cwd.join("TEAM.md").is_file()
                && cwd.join("agents").is_dir() =>
            {
                super::emit::intent_source_workspace(cwd, cwd)?
            }
            _ => path_workspace.clone().unwrap_or(cwd.canonicalize()?),
        },
    };
    let pinned_workspace = flags.contains_key("--workspace")
        || path_workspace.is_some()
        || matches!(&subject, Subject::Team { source: Some(_) })
        || (cwd.join("TEAM.md").is_file() && cwd.join("agents").is_dir());
    if !workspace.is_dir() {
        return Err(usage("workspace must be an existing directory"));
    }
    if path_workspace.is_some_and(|path| path != workspace) {
        return Err(usage("positional workspace conflicts with --workspace"));
    }
    if matches!(subject, Subject::Agent(_)) && flags.contains_key("--session-converge-deadline") {
        return Err(usage(
            "--session-converge-deadline applies only to team restart",
        ));
    }
    let session_converge_deadline_ms = flags
        .get("--session-converge-deadline")
        .map(|value| {
            super::emit::parse_seconds_ms(value).ok_or_else(|| usage("invalid session deadline"))
        })
        .transpose()?;
    let role_file = flags
        .get("--role-file")
        .map(|path| existing_path(cwd, path))
        .transpose()?;
    if role_file.as_ref().is_some_and(|path| !path.is_file()) {
        return Err(usage("--role-file must be an existing regular file"));
    }
    if pos.len() > 1 && (verb != Verb::Start || !matches!(subject, Subject::Agent(_)) || flags.contains_key("--role")) {
        return Err(usage("trailing role text requires an agent start and cannot be combined with --role"));
    }
    let mut patch = if verb == Verb::Start {
        let mut role_args = vec!["intent-agent".to_string()];
        for token in tokens.iter().take_while(|token| token.as_str() != "--") {
            if token.split_once('=').is_some_and(|(k, _)| {
                matches!(
                    k,
                    "--provider" | "--model" | "--effort" | "--bypass" | "--role" | "--profile" | "--cli-args"
                )
            }) {
                role_args.push(token.clone());
            }
        }
        super::emit::intent_role_patch(&role_args)?
    } else {
        RoleConfigPatch::default()
    };
    if pos.len() > 1 {
        patch.prompt = Some(pos[1..].join(" "));
    }
    if matches!(subject, Subject::Team { .. })
        && (patch != RoleConfigPatch::default() || role_file.is_some())
    {
        return Err(usage(
            "team start does not apply per-agent role patches; use start AGENT",
        ));
    }
    Ok(Intent {
        surface: Surface::Canonical,
        verb,
        subject,
        workspace,
        pinned_workspace,
        team: flags.get("--team").cloned(),
        session,
        session_converge_deadline_ms,
        dry_run: flags.contains_key("--dry-run"),
        json: flags.contains_key("--json"),
        role_file,
        patch,
    })
}

fn execute_plan(
    mut plan: Plan,
    execute: &mut impl FnMut(&Step) -> Result<CmdResult, CliError>,
    recheck: &mut impl FnMut(&Plan, &Step, bool) -> Result<(), CliError>,
) -> Result<CmdResult, CliError> {
    if let Some(reason) = plan.no_eligible {
        return Ok(CmdResult::from_json(
            json!({"ok":false,"action":plan.intent.verb,"surface":plan.intent.surface,"scope":plan.scope,"session_policy":plan.intent.session,"dry_run":plan.intent.dry_run,"status":"no_eligible_agents","phase":"planning","error":reason,"steps":[],"skipped":plan.skipped}),
            plan.intent.json,
        ));
    }
    let descriptions: Vec<_> = plan
        .steps
        .iter()
        .map(|s| {
            let mut value = json!({"action":s.name(),"agent":s.agent()});
            if let Step::UnifiedStart { request, description } = s {
                value["op"] = json!(description.op);
                value["declaration"] = description.declaration.clone();
                value["defaulted"] = description.defaulted.clone();
                if plan.intent.dry_run {
                    // Reuse the read-only admission; refusals remain deferred,
                    // and a prediction never grants the later lock-held start.
                    if let Some(orphan) = crate::lifecycle::seat_start::start(request, true)
                        .ok().and_then(|preview| preview.get("orphan_cleanup").cloned())
                    {
                        value["orphan_cleanup"] = orphan;
                    }
                }
            }
            if plan.intent.dry_run {
                runtime::preview_args(&plan, s, &mut value);
                runtime::route_receipt(s, &mut value);
            }
            value
        })
        .collect();
    if plan.intent.dry_run {
        let creates_team = plan.steps.iter().any(|step| match step {
            Step::CreateTeam(_) => true,
            Step::UnifiedStart { description, .. } => description.creates_team,
            _ => false,
        });
        let summary = creates_team.then(|| format!("creates team {} led by this leader", plan.scope.team.as_deref().unwrap_or("current")));
        return Ok(CmdResult::from_json(
            json!({"ok":true,"action":plan.intent.verb,"surface":plan.intent.surface,"scope":plan.scope,"session_policy":plan.intent.session,"dry_run":true,"summary":summary,"steps":descriptions,"skipped":plan.skipped,"deferred":["original lock-held owner/cohort admission","native/session admission not performed by the readonly planner"]}),
            plan.intent.json,
        ));
    }
    let mut results = Vec::new();
    let mut actual_scope = plan.scope.clone();
    let mut pending = false;
    let mut ok = true;
    let mut stop_succeeded = false;
    let mut effects = Vec::new();
    let mut partial_effect = false;
    let mut handler_effect_confirmed = false;
    let mut known_no_effect = true;
    let mut refusal_hint = None;
    let steps = plan.steps.clone();
    for step in &steps {
        // Resolve the bounded write set before the handler can change its row.
        let started_files = match recheck(&plan, step, stop_succeeded)
            .and_then(|_| runtime::started_file_indices(&plan, step)) {
            Ok(files) => files,
            Err(error) => {
                ok = false;
                known_no_effect = false;
                results.push(json!({"action":step.name(),"agent":step.agent(),"ok":false,"phase":"recheck","error":crate::redaction::redact_external_text(&error.to_string())}));
                break;
            }
        };
        let (result, profile_refused) = match step {
            Step::CreateTeam(_) => crate::lifecycle::profile_launch::observe_profile_preflight(|| execute(step)),
            _ => (execute(step), false),
        };
        let profile_refused = profile_refused && result.is_ok();
        let (success, receipt) = match result {
            Ok(result) => (
                result.exit == ExitCode::Ok,
                match result.output {
                    CmdOutput::Json(v) => v,
                    CmdOutput::Human(text) => json!({"text":text}),
                },
            ),
            Err(error) => (
                false,
                json!({"ok":false,"error":crate::redaction::redact_external_text(&error.to_string())}),
            ),
        };
        partial_effect |= receipt.get("status").and_then(Value::as_str) == Some("partial");
        let no_effect = matches!(
            receipt.get("status").and_then(Value::as_str),
            Some("preflight_blocked" | "blocked")
        ) && receipt["effects"]["coordinator_start"] == "not_attempted"
            && receipt["effects"]["worker_panes_started"]
                .as_array()
                .is_some_and(Vec::is_empty);
        known_no_effect &= no_effect;
        if let Some(effect) = receipt.get("effects") {
            let workers = effect
                .get("worker_panes_started")
                .and_then(Value::as_array)
                .is_some_and(|workers| !workers.is_empty());
            let stopped = effect.get("worker_seats_stopped").and_then(Value::as_array)
                .is_some_and(|seats| !seats.is_empty());
            let coordinator = effect.get("coordinator_start").and_then(Value::as_str);
            handler_effect_confirmed |= stopped || workers || coordinator == Some("running_confirmed");
            partial_effect |=
                stopped || workers || matches!(coordinator, Some("running_confirmed" | "attempted_unknown"));
            let mut entry = json!({"action":step.name(), "effects":effect});
            if let Some(agent) = step.agent() {
                entry["agent"] = json!(agent);
            }
            effects.push(entry);
        }
        let stop_unconfirmed = plan.intent.verb == Verb::Restart
            && matches!(step, Step::StopAgent(_))
            && success
            && receipt.get("stopped").and_then(Value::as_bool) != Some(true);
        let success = success && !stop_unconfirmed;
        if !success {
            refusal_hint = receipt
                .get("recovery")
                .and_then(Value::as_str)
                .or_else(|| {
                    receipt
                        .get("next_actions")
                        .and_then(Value::as_array)
                        .and_then(|actions| actions.first())
                        .and_then(Value::as_str)
                })
                .map(str::to_string);
        }
        if matches!(step, Step::CreateTeam(_)) {
            if let Some(team) = receipt
                .get("team")
                .and_then(Value::as_str)
                .filter(|team| !team.is_empty())
            {
                actual_scope.team = Some(team.to_string());
            }
        }
        pending |= success
            && (receipt.get("ready").and_then(Value::as_bool) == Some(false)
                || receipt.get("status").and_then(Value::as_str) == Some("pending_tool_load"));
        let mode = receipt.get("start_mode").or_else(|| receipt.get("mode")).and_then(Value::as_str)
            .unwrap_or_else(|| match step {
                Step::CreateTeam(_) if !success && profile_refused && receipt["status"] != "partial" => "not_applicable",
                Step::StopAgent(_) | Step::Shutdown(_) | Step::RestoreSpec { .. } => "not_applicable",
                _ if no_effect || receipt["status"] == "already_running" => "not_applicable",
                Step::UnifiedStart { .. } | Step::StartAgent(_) if success => match receipt["op"].as_str() {
                    Some("created" | "adopted" | "provider_changed" | "fresh") => "fresh",
                    Some("resumed") => "resumed",
                    _ => "unknown",
                },
                Step::RestartTeam(_) => {
                    let mut modes = receipt["agents"].as_array().into_iter().flatten()
                        .map(|row| row.get("restart_mode").and_then(Value::as_str));
                    match modes.next().flatten() {
                        Some(first) => modes.try_fold(first, |common, mode|
                            mode.map(|mode| if common == mode { common } else { "mixed" })).unwrap_or("unknown"),
                        None => "unknown",
                    }
                }
                _ => "unknown",
            });
        // Keep the original receipt (including private ownership evidence) for
        // the topology check. Only merge the public fields into the step.
        let phase = if stop_unconfirmed {
            "stop_not_confirmed"
        } else {
            "handler"
        };
        let mut result = json!({"action":step.name(),"agent":step.agent(),"ok":success,"phase":phase,"mode":mode});
        if let Step::UnifiedStart { description, .. } = step {
            result["op"] = json!(description.op);
            result["declaration"] = description.declaration.clone();
            result["defaulted"] = description.defaulted.clone();
        }
        if let Some(fields) = receipt.as_object() {
            for (key, field) in fields {
                match key.as_str() {
                    "leader_claim_receipt"
                    | "sibling_warning"
                    | "effects"
                    | "ok"
                    | "mode"
                    | "agent" => continue,
                    "phase" if !field.is_null() && field != phase => {
                        result["handler_phase"] = field.clone()
                    }
                    "phase" => continue,
                    "action" if field != step.name() && field != "start" => {
                        result["handler_action"] = field.clone()
                    }
                    "action" => continue,
                    "agent_id" if field == &result["agent"] => continue,
                    "start_mode" if field == mode => continue,
                    "dry_run" if field == false => continue,
                    "worker_readiness" if field == &receipt["readiness"] => continue,
                    "summary" | "reason" if success && receipt["status"] == "pending_tool_load" => {
                        continue
                    }
                    _ => result[key] = field.clone(),
                }
            }
        }
        if !success {
            if let Some(declaration) = result.get_mut("declaration").and_then(Value::as_object_mut) {
                declaration.remove("cli_args");
            }
        }
        runtime::route_receipt(step, &mut result);
        results.push(result);
        if success {
            let refreshed = started_files.into_iter().map(|index|
                std::fs::read(&plan.files[index].0).map(|bytes| (index, bytes)))
                .collect::<Result<Vec<_>, _>>();
            match refreshed {
                Ok(files) => for (index, bytes) in files { plan.files[index].1 = bytes; },
                Err(error) => {
                    ok = false;
                    known_no_effect = false;
                    results.push(json!({"action":step.name(),"agent":step.agent(),"ok":false,"phase":"file_refresh","error":crate::redaction::redact_external_text(&error.to_string())}));
                    break;
                }
            }
            if let Err(error) = runtime::advance_topology(&mut plan, step, &receipt) {
                ok = false;
                known_no_effect = false;
                results.push(json!({"action":step.name(),"agent":step.agent(),"ok":false,"phase":"topology_refresh","error":crate::redaction::redact_external_text(&error.to_string())}));
                break;
            }
        }
        if !success {
            ok = false;
            if plan.intent.verb != Verb::Start {
                break;
            }
        }
        if matches!(step, Step::StopAgent(_)) {
            if !success {
                break;
            }
            stop_succeeded = true;
        }
    }
    let partial = !ok
        && (stop_succeeded
            || partial_effect
            || results
                .iter()
                .any(|result| result.get("ok").and_then(Value::as_bool) == Some(true)));
    let recovery = if partial || (!ok && !known_no_effect) {
        let team = actual_scope
            .team
            .as_deref()
            .map(|team| format!(" --team {}", shell_quote(team)))
            .unwrap_or_default();
        Some(format!("team-agent doctor --workspace {}{team} --json; inspect confirmed/unknown effects before retrying; no automatic rollback is claimed", shell_quote(&actual_scope.workspace.to_string_lossy())))
    } else if !ok {
        refusal_hint
    } else {
        None
    };
    let mut value = json!({"ok":ok,"action":plan.intent.verb,"surface":plan.intent.surface,"scope":actual_scope,"session_policy":plan.intent.session,"status":if partial {"partial"} else if !ok {"failed"} else if pending {"pending"} else if results.is_empty() {if plan.intent.verb == Verb::Stop {"already_stopped"} else {"already_running"}} else {"actions_completed"},"steps":results,"skipped":plan.skipped,"effects":effects,"last_confirmed_effect":if stop_succeeded {Some("original_instance_stopped")} else if handler_effect_confirmed {Some("handler_effects_confirmed")} else {None},"current_state":if !ok {Some(if known_no_effect && !partial {"unchanged"} else {"unknown"})} else {None},"recovery":recovery});
    if ok
        && plan.intent.verb == Verb::Start
        && matches!(plan.intent.subject, Subject::Agent(_))
        && value
            .pointer("/steps/0/status")
            .is_some_and(|status| status == "recovering")
    {
        value["status"] = json!("recovering");
    }
    if let Some(receipt) = value["steps"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|step| step["ok"] == false)
        .cloned()
    {
        if !partial && receipt["status_class"] == "refused_resume_atomicity"
            && (receipt["runtime"] == "contract" || receipt["unresumable"].as_array().is_some_and(|rows|
                rows.iter().filter_map(|row| row["agent_id"].as_str()).any(|id|
                    plan.expected.get(id).is_some_and(|row| row["contract_instance"].is_string())))) {
            for field in ["status", "status_class", "unresumable", "next_action"] {
                value[field] = receipt[field].clone();
            }
            value["current_state"] = json!("unchanged");
            value["recovery"] = receipt["next_action"].clone();
        }
        for field in ["blockers", "next_actions"] {
            if let Some(detail) = receipt.get(field) { value[field] = detail.clone(); }
        }
    }
    append_restart_binding_status(&mut value);
    compact_execution(&mut value);
    Ok(CmdResult::from_json(value, plan.intent.json))
}

fn compact_execution(value: &mut Value) {
    let mut steps = value["steps"].take();
    for step in steps
        .as_array_mut()
        .into_iter()
        .flatten()
        .filter_map(Value::as_object_mut)
    {
        step.retain(|key, field| match key.as_str() {
            "agent" | "error" | "reason" | "last_confirmed_effect" => !field.is_null(),
            "team" | "workspace" => field != &value["scope"][key],
            "session_policy" | "current_state" | "recovery" => field != &value[key],
            "skipped" | "blockers" | "next_actions" | "warnings" => {
                !field.as_array().is_some_and(Vec::is_empty) && field != &value[key]
            }
            _ => true,
        });
    }
    value["steps"] = steps;
    if let Some(fields) = value.as_object_mut() {
        fields.retain(|key, field| match key.as_str() {
            "skipped" | "effects" | "blockers" | "next_actions" | "warnings" => {
                !field.as_array().is_some_and(Vec::is_empty)
            }
            "last_confirmed_effect" | "current_state" | "recovery" => !field.is_null(),
            _ => true,
        });
    }
}

fn append_restart_binding_status(value: &mut Value) {
    let binding = value.get("steps").and_then(Value::as_array).into_iter().flatten()
        .find(|receipt| receipt.get("leader_bind_ok").and_then(Value::as_bool) == Some(false))
        .cloned();
    let Some(binding) = binding else { return; };
    for field in ["leader_bind_ok", "leader_bind_reason", "warnings", "next_actions"] {
        if let Some(detail) = binding.get(field) { value[field] = detail.clone(); }
    }
    if value.get("ok").and_then(Value::as_bool) == Some(true)
        && binding.get("status").and_then(Value::as_str) == Some("restarted_binding_pending") {
        value["status"] = json!("restarted_binding_pending");
        value["current_state"] = json!("running");
    }
}

/// Pure registered-seat truth table. Caller supplies physical evidence, not status guesses.
fn seat_actions(
    verb: Verb,
    observation: Observation,
    explicit_stop: bool,
    patch: bool,
    team: bool,
) -> Result<Vec<&'static str>, CliError> {
    if team && matches!(verb, Verb::Start | Verb::Restart) && explicit_stop {
        return Ok(vec![]);
    }
    if verb == Verb::Start && observation == Observation::Live && explicit_stop {
        return Err(refusal("live process contradicts the explicit-stop fence; inspect the selected agent before start"));
    }
    if observation == Observation::Unknown {
        return Err(refusal(
            "unknown physical identity; no lifecycle action performed",
        ));
    }
    match (verb, observation) {
        (Verb::Start, Observation::Live) if patch => Err(refusal(
            "running agent: stop it before applying role settings",
        )),
        (Verb::Start, Observation::Live) => Ok(vec![]),
        (Verb::Start, Observation::ProviderExited) => Ok(vec!["stop", "start"]),
        (Verb::Start, _) => Ok(vec!["start"]),
        (Verb::Restart, Observation::Live | Observation::NativeReconcile | Observation::ProviderExited) => Ok(vec!["stop", "start"]),
        (Verb::Restart, Observation::StoppedVerified) => Ok(vec!["start"]),
        (Verb::Restart, _) => Err(refusal(
            "restart requires a registered, previously started agent",
        )),
        (Verb::Stop, Observation::StoppedVerified | Observation::Unstarted) => Ok(vec![]),
        (Verb::Stop, Observation::Live | Observation::NativeReconcile | Observation::ProviderExited) => Ok(vec!["stop"]),
        _ => Err(refusal("unsupported lifecycle observation")),
    }
}
