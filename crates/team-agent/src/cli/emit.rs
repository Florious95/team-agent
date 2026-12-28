//!
//! cli · emit — `emit`(--json vs 人读 dict 逐键)+ 顶层 `run` 调度(parser.py `main`)+
//! 人读标量/集合渲染(`human_value` / `json_dumps_like`)。

use super::models::cmd_models;
use super::spec::{command_spec, CommandKind, DispatchKind, MachineCommand, PreparedCommand, COMMAND_SPECS};
#[cfg(test)]
use super::spec::CommandTier;
use super::*;
use std::io::{ErrorKind, Write as _};

///
/// `emit`(`helpers.py:12-23`):`--json`→`compact JSON with sorted keys`;
/// 否则 dict 逐键 `key: value`(嵌套 dict/list 内联 compact json,`ensure_ascii=False`)、非 dict 直接 print。
/// 返回应打印到 stdout 的字符串(bin main 负责实际 println)。
pub fn emit(output: &CmdOutput, as_json: bool) -> Option<String> {
    emit_with_json_order(output, as_json, false)
}

pub(super) fn route_lines(value: &Value) -> Vec<String> {
    let mut lines = Vec::new();
    let mut report = |agent: &str, flags: &Value| {
        if let Some(flags) = flags.as_array() {
            let flags = flags.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", ");
            lines.push(format!("Route ignored for {agent}: {flags}"));
        }
    };
    for step in value["steps"].as_array().into_iter().flatten() {
        if let Some(agent) = step["agent"].as_str() {
            report(agent, &step["route_ignored"]);
        } else if let Some(seats) = step["route_ignored"].as_object() {
            for (agent, flags) in seats { report(agent, flags); }
        }
    }
    lines
}

fn emit_with_json_order(
    output: &CmdOutput,
    as_json: bool,
    preserve_json_order: bool,
) -> Option<String> {
    match output {
        CmdOutput::Human(text) => Some(crate::redaction::redact_external_text(text)),
        CmdOutput::Json(value) => {
            let value = crate::redaction::redact_external_value(value);
            if as_json {
                if value["schema"] == "team-agent.leaders.v2" && value["leaders"].is_array() {
                    // Keep a single JSON document, but give each route one searchable line.
                    let mut fields = value.as_object()?.iter().filter(|(k, _)| *k != "leaders")
                        .map(|(k, v)| format!("{}:{v}", json!(k))).collect::<Vec<_>>();
                    let rows = value["leaders"].as_array()?.iter().map(Value::to_string).collect::<Vec<_>>().join(",\n");
                    fields.push(format!("\"leaders\":[\n{rows}\n]"));
                    return Some(format!("{{{}}}", fields.join(",")));
                }
                return if preserve_json_order || value["schema"] == "team-agent.doctor.v1" {
                    serde_json::to_string(&value).ok()
                } else {
                    serde_json::to_string(&sort_json(&value)).ok()
                };
            }
            if let Value::Object(obj) = value {
                let mut lines: Vec<String> = obj
                    .iter()
                    .map(|(key, value)| format!("{key}: {}", human_value(value)))
                    .collect();
                lines.extend(route_lines(&Value::Object(obj)));
                Some(lines.join("\n"))
            } else {
                Some(human_value(&value))
            }
        }
    }
}

/// Reject malformed send input before lossy argv conversion can change the payload.
pub fn run_os(args: impl Iterator<Item = std::ffi::OsString>, cwd: Option<&Path>) -> ExitCode {
    let mut invalid_utf8 = false;
    let argv: Vec<_> = args
        .map(|arg| {
            arg.into_string().unwrap_or_else(|arg| {
                invalid_utf8 = true;
                arg.to_string_lossy().into_owned()
            })
        })
        .collect();
    if invalid_utf8
        && argv.first().is_some_and(|name| name == "send")
        && !super::arguments::has_flag("send", &argv[1..], "--help")
    {
        let error = CliError::Usage(crate::leader::prompt::TEXT_REQUIREMENT.into());
        return emit_parser_usage("send", &argv[1..], &error);
    }
    if invalid_utf8 && argv.first().is_some_and(|name| {
        matches!(name.as_str(), "start" | "agent" | "add-agent" | "start-agent")
            && super::arguments::has_flag(name, &argv[1..], "--cli-args")
            && !super::arguments::has_flag(name, &argv[1..], "--help")
    }) {
        let error = CliError::Usage("--cli-args requires valid UTF-8 JSON".into());
        return emit_parser_usage(&argv[0], &argv[1..], &error);
    }
    if let Some((command, args)) = argv.split_first().filter(|(cmd, args)| super::node::routed(cmd, args)) {
        if invalid_utf8 && !super::arguments::has_flag(command, args, "--help") {
            return emit_parser_usage(command, args, &CliError::Usage("invalid UTF-8 arguments".into()));
        }
        return run(&argv, cwd.unwrap_or(Path::new(".")));
    }
    if let Some(cwd) = cwd {
        return run(&argv, cwd);
    }
    let Some((command, args)) = argv.split_first() else {
        return run(&argv, Path::new("."));
    };
    match unlinked_cwd_scope(command, args) {
        Ok(base) if !invalid_utf8 => run(&argv, &base),
        Ok(_) => emit_parser_usage(
            command,
            args,
            &CliError::Usage("invalid UTF-8 arguments".into()),
        ),
        Err(error) => emit_parser_usage(command, args, &error),
    }
}

///
/// `main(argv)`(`parser.py:84`):**CLI 唯一进程入口**。Leader passthrough 早返回 →
/// 解析 argv 到 subcommand → 调对应 handler → 异常落盘 + 信封 + `ExitCode::Error` →
/// `consume_leader_inbox_summary` → `emit` → `result.ok is False ? Error : Ok`。
/// **行为入口**:契约可端到端跑 argv→(stdout, exit code)。
pub fn run(argv: &[String], cwd: &Path) -> ExitCode {
    crate::native_args::scoped(|| run_scoped(argv, cwd))
}

fn run_scoped(argv: &[String], cwd: &Path) -> ExitCode {
    let Some(command) = argv.first().map(String::as_str) else {
        println!("{}", default_help());
        return ExitCode::Ok;
    };
    if command == "__node-exec" {
        return super::node::serve(&argv[1..], cwd);
    }
    if super::node::routed(command, &argv[1..]) {
        return super::node::dispatch(command, &argv[1..], cwd)
            .unwrap_or_else(|error| emit_parser_usage(command, &argv[1..], &error));
    }
    if command == "route" {
        return super::route::run(&argv[1..]);
    }
    if command == "leader-role" {
        return super::leader_prompt::run(&argv[1..]);
    }
    #[cfg(unix)]
    {
        use crate::leader::start::rpc;
        match command {
            "__codex-worker"=>rpc::exit(crate::contract_runtime::app_server::run(&argv[1..])),
            "__structured-leader"=>rpc::exit(rpc::process::host(cwd,&argv[1..])),
            "structured"=>rpc::exit(crate::structured::command(cwd,&argv[1..]).map(|()|0)),
            "pair-leader"|"unpair-leader"=>rpc::exit(rpc::external::command(cwd,command,&argv[1..]).map(|()|0)),
            _=>{}
        }
    }
    if is_leader_passthrough_command(command) {
        return match cmd_leader_passthrough(command, &argv[1..], cwd) {
            Ok(result) => emit_result(result),
            Err(error) => emit_cli_error(command, &argv[1..], cwd, &error),
        };
    }
    if matches!(command, "-h" | "--help" | "help") {
        println!("{}", command_help(None));
        return ExitCode::Ok;
    }
    if matches!(command, "-V" | "--version") {
        println!("team-agent {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::Ok;
    }
    if let Some(result) = super::intent::run(command, &argv[1..], cwd) {
        return match result {
            Ok(result) => emit_result(result),
            Err(error) if command == "team" && argv.get(1).is_some_and(|arg| arg == "status") =>
                emit_cli_error_for_command("status", &argv[2..], cwd, &error),
            Err(error) => emit_cli_error_for_command(command, &argv[1..], cwd, &error),
        };
    }
    // Classify syntax/scope errors before dispatch; contextual status refusals
    // retain their existing stderr-only contract. Resolve the scope only once.
    let prepared = match command_spec(command).map(|spec| spec.kind) {
        Some(CommandKind::Dispatch(kind)) => match kind {
            DispatchKind::Send => Some(PreparedCommand::Send),
            DispatchKind::Locate => Some(PreparedCommand::Locate),
            DispatchKind::Migrate => Some(PreparedCommand::Migrate),
            DispatchKind::Schedule => Some(PreparedCommand::Schedule),
            DispatchKind::Status => Some(PreparedCommand::Status),
            DispatchKind::Restart => Some(PreparedCommand::Restart),
            DispatchKind::StopAgent => Some(PreparedCommand::StopAgent),
            DispatchKind::ResetAgent => Some(PreparedCommand::ResetAgent),
            DispatchKind::CloneAgent => Some(PreparedCommand::CloneAgent),
            DispatchKind::ForkAgent => Some(PreparedCommand::ForkAgent),
            DispatchKind::RemoveAgent => Some(PreparedCommand::RemoveAgent),
            DispatchKind::ClaimLeader => Some(PreparedCommand::ClaimLeader),
            DispatchKind::Approvals => Some(PreparedCommand::Approvals),
            DispatchKind::Inbox => Some(PreparedCommand::Inbox),
            DispatchKind::Doctor => Some(PreparedCommand::Doctor),
            DispatchKind::Leaders => Some(PreparedCommand::Leaders),
            DispatchKind::Models => Some(PreparedCommand::Models),
            DispatchKind::KiroLeader => Some(PreparedCommand::Kiro),
            DispatchKind::InstallSkill => Some(PreparedCommand::InstallSkill),
            DispatchKind::Profile => Some(PreparedCommand::Profile),
            DispatchKind::Start | DispatchKind::Stop | DispatchKind::Team | DispatchKind::Agent
            | DispatchKind::Node | DispatchKind::AddAgent | DispatchKind::StartAgent | DispatchKind::Route | DispatchKind::LeaderRole => None,
        },
        Some(CommandKind::LeaderPassthrough { .. }) | None => MachineCommand::parse(command).map(PreparedCommand::Machine),
    };
    if let Some(kind) = prepared {
        let checked = match prepare_control_args(command, &argv[1..], cwd) {
            Ok(checked) => checked,
            Err(error) => return emit_parser_usage(command, &argv[1..], &error),
        };
        let error_args = checked.tokens.clone();
        return match dispatch_prepared(kind, command, checked, cwd) {
            Ok(exit) => exit,
            Err(error) => emit_cli_error_for_command(command, &error_args, cwd, &error),
        };
    }
    // Every live route has returned. Only retired names and spelling suggestions remain.
    match dispatch(command, &argv[1..], cwd) {
        Ok(exit) => exit,
        Err(error) => emit_cli_error_for_command(command, &argv[1..], cwd, &error),
    }
}

fn emit_cli_error_for_command(
    command: &str,
    args: &[String],
    cwd: &Path,
    error: &CliError,
) -> ExitCode {
    let input_command = command;
    let command = super::intent::canonical_start_command(command);
    let missing_input = matches!(error, CliError::Usage(message) if message.starts_with("missing ") || message.starts_with("Provide ") || matches!(message.as_str(), "add-agent requires --provider <name>" | "--source is required unless --uninstall"));
    if command_spec(command).is_some() && missing_input {
        let help = command_help(Some(command));
        let explanation = match error {
            CliError::Usage(message) => match message.as_str() {
                "missing agent" | "missing source_agent" => "Provide an agent name.".to_string(),
                "missing profile command" => {
                    "Provide a profile operation: init, doctor or show.".to_string()
                }
                "missing profile name" => "Provide an authentication/proxy profile name.".to_string(),
                "add-agent requires --provider <name>" => {
                    "Select a provider with --provider, or supply a role file with --role-file.".to_string()
                }
                other => other
                    .strip_prefix("missing ")
                    .map(|field| format!("Provide the required argument: {field}."))
                    .unwrap_or_else(|| other.to_string()),
            },
            _ => error.to_string(),
        };
        if super::arguments::has_flag(input_command, args, "--json") {
            let payload = error.to_payload(Path::new(""), command);
            let mut value = serde_json::to_value(payload)
                .unwrap_or_else(|_| serde_json::json!({"ok": false, "error": error.to_string()}));
            value["error"] = serde_json::json!(explanation);
            value["action"] = serde_json::json!(format!("team-agent {command} --help"));
            value["next_actions"] = serde_json::json!([format!(
                "Complete the required arguments using the Examples in team-agent {command} --help"
            )]);
            println!("{value}");
        } else {
            eprintln!("{explanation}\n\n{help}");
        }
        ExitCode::Usage
    } else if command == "status" {
        emit_status_cli_error(error, super::arguments::has_flag(input_command, args, "--json"))
    } else if matches!(error, CliError::Usage(_)) {
        emit_parser_usage(input_command, args, error)
    } else {
        emit_cli_error(command, args, cwd, error)
    }
}

#[cfg(test)]
pub(crate) fn __test_runtime_error_emitter(command: &str, cwd: &Path, error: &CliError) -> ExitCode {
    emit_cli_error(command, &[], cwd, error)
}

fn emit_status_cli_error(error: &CliError, as_json: bool) -> ExitCode {
    let normalized = normalize_cli_error(error);
    let payload_error = normalized.as_ref().unwrap_or(error);
    let safe_error = crate::redaction::redact_external_text(&payload_error.to_string());
    if as_json {
        let mut value = serde_json::to_value(payload_error.to_payload(Path::new(""), "status"))
            .unwrap_or_else(|_| serde_json::json!({"ok": false}));
        value["error"] = Value::String(safe_error);
        println!("{}", crate::redaction::redact_external_value(&value));
    } else {
        eprintln!("error: {safe_error}");
    }
    ExitCode::Error
}

#[cfg(test)]
#[test]
fn observation_help_keeps_the_one_shot_reminder() {
    for name in ["inbox", "status", "doctor"] {
        let help = command_help(Some(name)).to_lowercase();
        assert!(help.contains("not poll"), "{name}: {help}");
    }
}

pub(super) fn emit_result(r: CmdResult) -> ExitCode {
    let mut text = emit_with_json_order(&r.output, r.as_json, r.preserve_json_order);
    if !r.as_json {
        if let CmdOutput::Json(value) = &r.output {
            if value["leader_bind_ok"] == true && crate::state::node_owner::caller().is_some() {
                text.get_or_insert_with(String::new).push_str("\nLeader: mailbox.");
            }
            if let Some(cmd) = value["reply_command"].as_str() {
                let output = text.get_or_insert_with(String::new);
                output.push_str(&format!("\nReplies: {cmd}"));
            }
        }
    }
    write_result(&r, text)
}

fn write_observation(rendered: output_limit::Rendered) -> ExitCode {
    write_result(&rendered.result, rendered.text)
}

fn write_result(r: &CmdResult, text: Option<String>) -> ExitCode {
    let persisted_message_id = match &r.output {
        CmdOutput::Json(value) => value["message_id"].as_str(),
        _ => None,
    };
    if let Some(text) = text {
        if let Err(error) = write_stdout_line(&text) {
            if let Some(message_id) = persisted_message_id {
                let stderr = std::io::stderr();
                let mut stderr = stderr.lock();
                let _ = writeln!(
                    stderr,
                    "Output unavailable; the message was persisted with message_id={message_id}. Wait for pushed replies; use team-agent inbox leader -n 3 only for deliberate history review. Do not poll or resend."
                );
            }
            return if error.kind() == ErrorKind::BrokenPipe {
                r.exit
            } else {
                ExitCode::Error
            };
        }
    }
    r.exit
}

fn write_stdout_line(text: &str) -> std::io::Result<()> {
    let stdout = std::io::stdout();
    let mut stdout = stdout.lock();
    stdout.write_all(text.as_bytes())?;
    stdout.write_all(b"\n")
}

#[cfg(test)]
pub(crate) fn __test_dispatch(
    command: &str,
    args: &[String],
    cwd: &Path,
) -> Result<ExitCode, CliError> {
    let argv = [vec![command.to_owned()], args.to_vec()].concat();
    Ok(run(&argv, cwd))
}

fn dispatch(command: &str, _args: &[String], _cwd: &Path) -> Result<ExitCode, CliError> {
    let message = match command {
        "leader-prompt" => "'leader-prompt' is retired; use team-agent leader-role".into(),
        "shutdown" => "'shutdown' is retired; use team-agent stop [--workspace WORKSPACE] [--team TEAM]".into(),
        "quick-start" => "'quick-start' is retired; use team-agent start --from TEAMDIR [--workspace WORKSPACE] [--team TEAM]".into(),
        "coordinator" => "'coordinator' is retired; use 'team-agent schedule' for timed work.".into(),
        "attach-leader" | "takeover" => format!("{command} is retired; use team-agent claim-leader from the intended leader terminal (--confirm to replace a live leader)"),
        _ => return Ok(emit_unknown_subcommand_usage(command)),
    };
    Err(CliError::Usage(message))
}

fn prepare_control_args(command: &str, args: &[String], cwd: &Path) -> Result<super::arguments::CheckedArgs, CliError> {
    let mut checked = super::arguments::parse(command, args)?;
    if !checked.help && command == "schedule" {
        super::schedule::validate(&checked.tokens, cwd)?;
    }
    let raw_send = command == "send" && super::arguments::has_flag(command, &checked.tokens, "--socket");
    if !checked.help && !raw_send { checked.tokens = resolve_command_scope(command, checked.tokens, cwd)?; }
    Ok(checked)
}

// Raw sends and read-only lookups must not create a workspace error log.
fn emit_unlogged_error(command: &str, error: String, action: &str, as_json: bool) -> ExitCode {
    let safe = crate::redaction::redact_external_text(&error);
    if as_json {
        let mut payload = CliError::Runtime(error).to_payload(Path::new(""), command);
        payload.error = safe;
        payload.action = action.into();
        println!(
            "{}",
            crate::redaction::redact_external_value(&json!(payload))
        );
    } else {
        eprintln!("error: {safe}");
    }
    ExitCode::Error
}

fn dispatch_prepared(kind: PreparedCommand, command: &str, checked: super::arguments::CheckedArgs, cwd: &Path) -> Result<ExitCode, CliError> {
    use PreparedCommand::*;
    if checked.help {
        if matches!(kind, Machine(_)) {
            eprintln!("{HUMAN_NAVIGATION}");
            return Ok(ExitCode::Usage);
        }
        println!("{}", command_help(Some(command)));
        return Ok(ExitCode::Ok);
    }
    let args = checked.tokens.as_slice();
    if args.iter().all(|arg| arg == "--json")
        && matches!(kind, Send | Inbox | StopAgent | ResetAgent | CloneAgent | ForkAgent | RemoveAgent | Profile)
    {
        return Err(CliError::Usage(
            "Provide the agent name, task message or required command settings; see Usage and Examples below".to_string(),
        ));
    }
    if matches!(kind, StopAgent | ResetAgent | CloneAgent | ForkAgent | RemoveAgent) {
        if let Some(refused) = guard_alias(command, args, cwd) { return Ok(emit_result(refused)); }
    }
    match kind {
        Send => {
            let parsed = parse_args(args);
            if parsed.socket.is_some() || parsed.dialect.is_some() {
                let socket = parsed.socket.as_deref().ok_or_else(|| CliError::Usage("raw send requires --socket".into()))?;
                let pane = parsed.pane.as_deref().ok_or_else(|| CliError::Usage("raw send requires --pane".into()))?;
                if parsed.targets.is_some() || parsed.to_name.is_some() || parsed.to_leader.is_some() || parsed.mailbox {
                    return Err(CliError::Usage("raw send cannot be combined with semantic addressing or --mailbox".into()));
                }
                let message = send_message(&parsed, cwd, 0)?;
                let receipt = crate::direct_delivery::send_raw(
                    socket,
                    pane,
                    parsed.dialect.as_deref(),
                    &message.join(" "),
                    parsed.detail,
                );
                Ok(match receipt {
                    Ok(value) => emit_result(CmdResult::from_json(value, parsed.json)),
                    Err(error) => emit_unlogged_error(
                        command, error, "Check the tmux socket and inspect the pane before sending again.", parsed.json,
                    ),
                })
            } else {
                let request = send_args(args, cwd)?;
                let mut result = if super::arguments::has_flag(command, args, "--bare") {
                    cmd_send_bare(&request)?
                } else if let Some(statuses) = parsed.report_status.as_deref() {
                    send::cmd_send_with_status(&request, statuses)?
                } else {
                    cmd_send(&request)?
                };
                if let CmdOutput::Json(value) = &result.output {
                    if !result.as_json && value["status"] == "refused" {
                        let safe = crate::redaction::redact_external_value(value);
                        eprintln!("error: {}\naction: {}\nlog: no targets attempted",
                            safe["error"].as_str().unwrap_or_default(), safe["action"].as_str().unwrap_or_default());
                        return Ok(result.exit);
                    }
                }
                if !parsed.detail {
                    if let CmdOutput::Json(value) = &mut result.output {
                        let mailbox_leader = value["recipient"] == "leader" && value["status"] == "stored"
                            && crate::state::node_owner::select(&request.workspace, request.team.as_deref())
                                .is_some_and(|selected| crate::state::node_owner::is_node(&selected.state["team_owner"]));
                        send::brief(value);
                        if mailbox_leader { value["live"] = json!(false); }
                        if !result.as_json {
                            let text = send::human_brief(&crate::redaction::redact_external_value(value));
                            return Ok(write_result(&result, Some(text)));
                        }
                    }
                }
                Ok(emit_result(result))
            }
        },
        Locate => {
            let parsed = parse_args(args);
            let parsed = LocateArgs {
                workspace: workspace(&parsed, cwd),
                team: parsed.team,
                search: parsed.search,
                all: super::arguments::has_flag(command, args, "--all"),
                json: parsed.json,
            };
            let team = parsed.team.as_deref();
            let located = if parsed.search.is_none() && !parsed.all {
                crate::direct_delivery::locate(&parsed.workspace, team)
            } else {
                crate::direct_delivery::locate_filtered(
                    &parsed.workspace, team, parsed.search.as_deref(), parsed.all,
                ).map_err(|error| error.message)
            };
            let value = match located {
                Ok(value) => value,
                Err(error) if error == "team not started" || crate::direct_delivery::directory_with_reason(&parsed.workspace, team)
                    .is_err_and(|e| matches!(e.code, "team_key_not_found" | "state_not_found" | "workspace_not_found")) =>
                {
                    let error = team.map_or_else(|| "team not started".into(), |name| format!("team not started: {name}"));
                    return Ok(emit_unlogged_error(
                        command, error, "Use team-agent start AGENT [--team TEAM] before looking up endpoints.", parsed.json,
                    ));
                }
                Err(error) => return Err(CliError::Usage(error)),
            };
            Ok(write_observation(output_limit::locate(value, &parsed)))
        },
        Migrate => {
            #[cfg(unix)] {
                let parsed = parse_args(args);
                let team = parsed.team.as_deref().ok_or_else(|| CliError::Usage("migrate requires --team TEAM".into()))?;
                let value = crate::contract_runtime::backend::migrate(&workspace(&parsed, cwd), team)
                    .map_err(|error| CliError::Runtime(error.to_string()))?;
                Ok(emit_result(CmdResult::from_json(value, parsed.json)))
            }
            #[cfg(not(unix))] {
                Err(CliError::Usage("native contract migration requires Unix".into()))
            }
        },
        Schedule => super::schedule::run(args, cwd).map(emit_result),
        Status => cmd_status_for_team(&status_args(args, cwd), parse_args(args).team.as_deref())
            .map(emit_result),
        Restart => {
            let request = restart_args(args, cwd)?;
            let team = request.team.as_deref();
            if let Some(value) = crate::state::node_owner::guard(&request.workspace, team, true) {
                return Ok(emit_result(CmdResult::from_json(value, request.json)));
            }
            let cursor = crate::state::node_owner::cursor(&request.workspace, team);
            let mut result = cmd_restart(&request)?;
            if let CmdOutput::Json(value) = &mut result.output {
                crate::state::node_owner::replies(value, &request.workspace, team, cursor.as_deref(), true);
            }
            Ok(emit_result(result))
        },
        StopAgent => cmd_stop_agent(&stop_agent_args(args, cwd)?).map(emit_result),
        ResetAgent => cmd_reset_agent(&reset_agent_args(args, cwd)?).map(emit_result),
        CloneAgent => cmd_clone_agent(&clone_agent_args(args, cwd)?).map(emit_result),
        ForkAgent => cmd_fork_agent(&fork_agent_args(args, cwd)?).map(emit_result),
        RemoveAgent => cmd_remove_agent(&remove_agent_args(args, cwd)?).map(emit_result),
        ClaimLeader => cmd_claim_leader(&claim_leader_args(args, cwd)).map(emit_result),
        Approvals => cmd_approvals(&approvals_args(args, cwd)).map(emit_result),
        Inbox => {
            let inbox = inbox_args(args, cwd)?;
            match flag_value(args, "--after") {
                Some(cursor) => {
                    let wait = flag_value(args, "--wait").and_then(|s| s.parse().ok());
                    cmd_inbox_after(&inbox, &cursor, wait)
                }
                None => cmd_inbox(&inbox),
            }
            .map(emit_result)
        }
        Doctor => cmd_doctor(&doctor_args(args, cwd)).map(emit_result),

        Leaders => Ok(write_observation(cmd_leaders(&leaders_args(args, cwd)?))),
        Models => cmd_models(&models_args(args)?).map(emit_result),
        Kiro => Ok(emit_result(cmd_kiro_leader(args))),

        InstallSkill => cmd_install_skill(&install_skill_args(args)?).map(emit_result),
        Profile => cmd_profile(&profile_args(args, cwd)?).map(emit_result),

        Machine(machine) => dispatch_machine(machine, args, cwd),
    }
}

fn dispatch_machine(command: MachineCommand, args: &[String], cwd: &Path) -> Result<ExitCode, CliError> {
    match command {
        MachineCommand::Wait => cmd_wait(&wait_args(args, cwd)?).map(emit_result),
        MachineCommand::AttachAppServerLeader => {
            cmd_attach_app_server_leader(&attach_app_server_leader_args(args, cwd)?)
                .map(emit_result)
        }
    }
}

// Command grammar, not provider identity parsing: these are top-level CLI
// passthrough verbs for starting a leader under a provider executable.
const LEADER_PASSTHROUGH_COMMANDS: &[&str] = &["codex", "claude", "copilot", "grok", "agy", "pi"];

pub(crate) fn is_leader_passthrough_command(command: &str) -> bool {
    LEADER_PASSTHROUGH_COMMANDS.contains(&command)
        && matches!(
            command_spec(command).map(|spec| spec.kind),
            Some(CommandKind::LeaderPassthrough { .. })
        )
}


pub(crate) fn default_help() -> String {
    let mut out = String::from("Team Agent: create a team, send tasks, read replies and shut down safely.\n\n1. Prepare agents\n   For one new or stopped seat, choose a standing role; no files are required. Omitted launch settings use safe defaults and are reported in defaulted. Existing agents/*.md declarations are adopted. Use --from for a prepared team source.\n2. Open a leader and create the team\n   With a provider installed and signed in, run team-agent pi (or claude/codex).\n   Provider launch automatically binds the leader and publishes its discovery entry when no live leader exists.\n   A live leader on another terminal is preserved; claim-leader --confirm is the explicit recovery/preemption path.\n   In that leader's tool context, define a role and start the agent. Start does not send a task.\n   team-agent start worker --role 'You check arithmetic and explain the results.'\n   For an existing team, run team-agent start. Verified live members stay unchanged; explicitly stopped members remain stopped. Use team-agent start worker to reactivate one seat.\n   Use team restart for a deliberate restart (session auto); legacy bare restart retains preserve. To deliberately discard one agent's session, use team-agent agent reset worker --discard-session; this is not preserve recovery. Do not take over or delete an existing team.\n3. Send tasks and read replies\n   Assign the first task separately with team-agent send AGENT MESSAGE:\n   team-agent send worker 'Calculate 245 * 37 and reply to the leader.'\n   Sending is not completion; stop tool calls and wait for a pushed reply.\n   Use team-agent inbox leader -n 3 or team-agent status only for a deliberate one-shot inspection; do not poll.\n4. Diagnose and stop\n   team-agent doctor --workspace .\n   team-agent stop --workspace . --json\n   Verify this team's residual resources are empty, then diagnose the selected workspace.\n\nSelect workspace/team scope with --workspace/--team. Discover model names with models.\nWindows ConPTY requires a Windows host and an installed shim; tmux commands are not a generic Windows path.\n");
    append_help_section(
        &mut out,
        "Getting started",
        &["start", "send", "schedule", "status", "models", "inbox"],
    );
    append_help_section(&mut out, "Team lifecycle", &["stop", "team", "restart"]);
    append_help_section(
        &mut out,
        "Agent lifecycle",
        &["agent"],
    );
    append_help_section(
        &mut out,
        "Observation and collaboration",
        &["locate", "leaders", "doctor", "approvals"],
    );
    append_help_section(
        &mut out,
        "Configuration",
        &["route", "leader-role", "profile", "install-skill", "node"],
    );
    append_help_section(
        &mut out,
        "Guided recovery",
        &["claim-leader"],
    );
    append_help_section(
        &mut out,
        "Leader launch",
        &["pi", "codex", "claude", "copilot", "grok", "agy", "kiro"],
    );
    out.push_str("\nCommand arguments and examples: team-agent <command> --help");
    out
}

fn append_help_section(out: &mut String, title: &str, names: &[&str]) {
    out.push('\n');
    out.push_str(title);
    out.push_str(":\n");
    for name in names {
        if let Some(spec) = command_spec(name).filter(|spec| spec.default_help) {
            out.push_str(&format!("  {:<13} {}\n", spec.name, spec.summary));
        }
    }
}

///
/// Test-only public accessor for `command_help` — allows integration
/// tests to grep the help copy without depending on internal parser
/// machinery.
pub fn __test_command_help(command: Option<&str>) -> String {
    command_help(command)
}

pub(super) const TEAM_TEMPLATE: &str =
    "---\nname: current\n---\nA small team for a command-line example.\n";
pub(super) const WORKER_TEMPLATE: &str = "---\nname: worker\nrole: assistant\nprovider: pi\nmodel: openai-codex/gpt-6-luna\nauth_mode: subscription\ndangerously_skip_permissions: false\n---\nComplete the task and send a concise reply to the leader.\n";
const HUMAN_NAVIGATION: &str = "Use team-agent --help to list available commands.";

pub(super) fn command_help(command: Option<&str>) -> String {
    let command = command.map(super::intent::canonical_start_command);
    if let Some(name) = command.filter(|name| matches!(*name, "start" | "stop" | "team" | "agent")) {
        return super::intent::help(name);
    }
    let Some(name) = command else {
        return default_help();
    };
    let Some(spec) = command_spec(name) else {
        return HUMAN_NAVIGATION.to_string();
    };
    if name == "route" {
        return super::route::HELP.to_string();
    }
    if name == "leader-role" {
        return super::leader_prompt::HELP.to_string();
    }
    let (details, examples, next) = match name {
        "node" => ("team-agent node add NAME SSH_TARGET [--workspace REMOTE_DIR] [--json]\nteam-agent node list [--json]\nteam-agent node remove NAME [--json]\nVerify SSH login and team-agent before registration. Use an absolute remote path or ~/. No credentials are stored. Removing a node does not stop teams.",
            "team-agent node add build builder --workspace '~/project'\nteam-agent node list --json\nteam-agent node remove build", "Add --node NAME to follow-up commands. SSH failures never run the command locally."),
        "send" => ("Start does not send a task. Use team-agent send AGENT MESSAGE to assign the first task.\n<agent> is an agent name from the read-only endpoint snapshot.\nChoose exactly one message source: MESSAGE..., --file PATH or --stdin (read until EOF). Text must be nonempty UTF-8 without NUL. File and stdin preserve trailing newlines.\nPaste + Enter completes synchronously without coordinator queues or SQLite writes. Physical success is not provider acceptance.\n--socket SOCKET --pane TARGET [--dialect PROVIDER] pastes straight into any tmux pane without team state or caller checks. The snapshot provider, or for raw sends the pane's running command, selects the native sequence: Claude/Cursor/Antigravity 100ms, Grok 150ms, Pi/Codex no floor, then one Enter; unknown programs get one Enter.\nExplicit double-enter submits twice; cursor-double-enter retains Cursor\'s 100ms floor. A raw send presses one extra Enter only when its text is provably still in the composer; nothing is retyped and there is never a third Enter.\n--mailbox appends to the independent inbox without injecting into the conversation.\n--task ID opens a task for the recipient before live submission. Add --report-status done,failed to restrict report_result to a comma-separated list of exact, case-sensitive statuses. A stored result closes the task.\nUse --detail when sending for the full receipt (including dedupe_key and delivery evidence). Do not resend to get details.\n--bare is trusted leader/operator native input to one live non-leader worker (Claude/Codex/Pi only). It preserves one nonblank line up to 512 UTF-8 bytes, rejects control characters and /exit or /quit (use team-agent stop <agent>), and requires an empty idle composer. It conflicts with mailbox, fanout, raw endpoints and task/presentation flags. With --file or --stdin, --bare rejects even a trailing newline; nothing is trimmed.\nBare uses exact stdin-buffer bytes, no heading/token/Codex newline, a 100ms floor and one Enter. Pi uses bracketed paste; Claude/Codex do not. The inbox audit records framing=bare; uncertain input is never automatically replayed. In --detail, accepted=null and session_binding=not_reobserved are not native completion or session reconciliation. Tokens after -- are payload.",
            "team-agent send worker 'Calculate 245 * 37 and reply to the leader.'\nteam-agent send worker 'Review the changes' --workspace . --team help-demo\nteam-agent send leader 'Status update from my team' --workspace ../other-project --team other-team\nteam-agent send worker 'Read this when next available' --mailbox\nteam-agent send worker --stdin <<'EOF'\nReview `src/main.rs` and report back.\nEOF",
            "Physical submission is not acceptance or completion. Wait for pushed replies; use inbox/status/doctor only for a deliberate one-shot inspection, never polling or repeated sends."),
        "locate" => ("Read the endpoint snapshot and list live tmux panes without starting or contacting the coordinator.\nSeats recorded as running but not found are listed as unavailable. Stopped seats and ended teams are only counted; --all lists them.\n--search matches part of a team or agent name, or a whole pane id or provider. Output over 8192 bytes is refused with counts; narrow it with --search or --team.",
            "team-agent locate --workspace . --json\nteam-agent locate --team help-demo", "Use the socket, pane_id and dialect for raw send, or the agent name for workspace-scoped send."),
        "schedule" => ("add requires exactly one of --in or --every and non-empty --text. Durations are positive integers followed by ms, s, m, h or d.\nlist shows active reminders; cancel takes the sched_<hex> id returned by add.",
            "team-agent schedule add --in 10m --text 'Check progress'\nteam-agent schedule add --every 1h --text 'Review status'\nteam-agent schedule list --json\nteam-agent schedule cancel sched_1",
            "Uses durable job files and an on-demand OS-supervised agenda. A stored job with activation: inactive is not reliably scheduled. The runner exits after 60 idle seconds. Cancellation stops unclaimed jobs; already-running attempts are not revoked. Recurring work skips missed intervals rather than replaying a burst."),
        "migrate" => ("Explicit maintenance-window M3 native contract import. Stop old-release lifecycle commands first. Retains the read-only source and a scoped logical snapshot; preserves identities, generations and session ownership; never replays the retired outbox. Repeating the command is safe. Unmigrated team teardown imports before stopping.",
            "team-agent migrate --workspace . --team help-demo --json", "Use only the new release afterward. Verify status; stop/start the selected seats to refresh their native helpers."),
        "inbox" => ("<agent> is the recipient name; -n/--limit bounds the message count (default 3). Reading replies does not consume or resend messages.\nPrograms can read forward with --after CURSOR --json: use 0 for the beginning, end for the current tail, or a returned cursor for the same team and recipient. Use a positive limit.\n--wait SECONDS (1–3600) waits for new records only if none are ready. A timeout returns an empty page.",
            "team-agent inbox leader -n 3\nteam-agent inbox worker --limit 5\nteam-agent inbox leader --workspace . --team help-demo --json\nteam-agent inbox leader --after end --wait 60 --json", "Stop issuing tool calls and wait for a pushed reply. Do not poll or inspect worker terminal content."),
        "status" => ("Optional <agent> selects one agent. --summary and --detail keep the same node fields. Only --detail --json adds contract_seats tool evidence.\nNine fields: name/provider/model/effort/runtime_status/activity/health/session_name/tmux_command.\nRuntime, activity and health are distinct. unknown means insufficient evidence; null means unset. No default model is guessed.",
            "team-agent status\nteam-agent status worker\nteam-agent status --workspace . --team help-demo --json", "Wait for pushed replies. Do not poll; use inbox or doctor for a one-shot inspection."),
        "models" => ("--provider selects the provider, default pi. QUERY or --search performs keyword search; they are mutually exclusive.\nUse cursor (or cursor-agent, agent, cursor_agent) for the contract-native Cursor catalog. Copilot has no model discovery entrypoint here. Results come from the native catalog, not guesses. More than 10 matches? Only the count is shown; narrow with --search TEXT.",
            "team-agent models --provider pi\nteam-agent models --provider pi --search luna\nteam-agent models --provider cursor --json", "Use the exact returned model in a role file or team-agent start AGENT --model MODEL; stop a running seat before changing its settings."),
        "restart" => ("restart AGENT and team restart default to --session auto; bare/explicit-path restart keeps preserve.\n--session preserve requires continuation evidence; auto permits only the original legal fresh fallback, not guaranteed saved memory.\n--dry-run plans without lifecycle effects. --allow-fresh is the legacy authorized opt-in; --session-converge-deadline is in seconds.",
            "team-agent restart worker --dry-run --json\nteam-agent restart worker --session preserve --workspace . --dry-run --json", "Use team-agent team restart for deliberate team recovery; choose --session preserve when context must be retained. Team restart leaves explicitly stopped seats alone; team-agent start intentionally activates the roster. Inspect partial/unknown outcomes with status/doctor, never blind reset or retry."),
        "stop-agent" => ("Compatibility single-agent stop; configuration and saved session associations are retained, not removed.",
            "team-agent stop-agent worker\nteam-agent stop-agent worker --workspace . --team help-demo --json", "Prefer team-agent stop worker. Verify the stopped result; intentionally wake with team-agent start worker, then check status before sending new work."),
        "reset-agent" => ("Explicit reset requires --discard-session. Stops the old process, clears the saved association and attempts fresh startup. Not all native history is deleted.",
            "team-agent agent reset worker --discard-session\nteam-agent agent reset worker --discard-session --workspace . --team help-demo --json", "Prefer team-agent agent reset worker --discard-session only after explicit context-loss approval. Never use reset as a resume-refusal fallback; check the actual result/status before sending new work."),
        "clone-agent" => ("<agent> is the source; --as names the new agent; --label sets a readable label.\nCopies configuration, not a complete conversation.",
            "team-agent agent clone worker --as reviewer\nteam-agent agent clone worker --as reviewer --label 'Review agent' --workspace .", "Prefer team-agent agent clone worker --as reviewer. Check the new agent with status, then send it an independent task; original capability gates still apply."),
        "fork-agent" => ("<agent> is the source; --as names the new agent; --label sets a readable label.\nRequires captured context and admitted new-seat fork capability. Unsupported providers refuse without fallback.",
            "team-agent agent fork worker --as experiment\nteam-agent agent fork worker --as experiment --workspace . --team help-demo --json", "Prefer team-agent agent fork worker --as experiment where admitted. Inspect status before sending work; finish with team-agent stop experiment or the explicit agent remove operation."),
        "remove-agent" => ("Explicit removal requires --confirm. Spec-defined agents also require --from-spec; dynamic agents do not.\nDeletes only the managed role copy, not external user files. Stop a running agent first.\n--force stops/removes a running agent only with explicit authorization and the original safety checks.",
            "team-agent agent remove reviewer --confirm\nteam-agent agent remove reviewer --from-spec --confirm --workspace . --team help-demo --json", "Prefer team-agent agent remove reviewer --confirm with any required --from-spec. Save replies first and verify the resulting scope/status; do not force-clean other agents."),
        "leaders" => ("Lists live leaders by default, one entry per leader; --all includes stale registrations and --stale selects stale entries.\nQUERY/--search matches part of a workspace, team or name, or a whole pane id, provider or session id. Output over 8192 bytes is refused with counts; narrow it with --search or --workspace.\n--prune removes verified retired registrations; preview with --dry-run.",
            "team-agent leaders\nteam-agent leaders --search TEXT --json\nteam-agent leaders --prune --dry-run", "One live leader: team-agent send leader 'message' --workspace DIR. Several: use the printed command. Registry cleanup is not process shutdown."),
        "doctor" => ("Checks the selected team’s six runtime links: scope, host, seats, storage, dispatch, and return.\nDiagnosis does not execute repairs. The storage probe uses a self-cleaning scratch file.",
            "team-agent doctor --workspace .\nteam-agent doctor --workspace . --team help-demo --json", "Follow the actual issue and selected-team scope. A suggested repair is not an executed repair. Wait for pushed replies. Do not poll; rerun only after a new event, relevant action or explicit request."),
        "approvals" => ("Optional <agent> selects one agent. Observes permission prompts without granting approval.",
            "team-agent approvals\nteam-agent approvals worker --json", "Verify the requested permission, handle it in the actual provider prompt, then check status."),
        "profile" => ("init creates a profile; doctor checks it; show displays settings. NAME is the profile name.\n--auth-mode selects authentication; --proxy-mode direct bypasses proxies and inherit uses the environment proxy.\nProfiles belong to the selected workspace, not automatically to an isolated --team. Do not expose credentials.",
            "team-agent profile init local --auth-mode subscription\nteam-agent profile doctor local\nteam-agent profile show local", "After validation, use team-agent start AGENT --profile local; stop a running seat before changing settings. Use native sign-in when needed, never copy external credentials."),
        "install-skill" => ("--source must be a verified skill directory; --target selects codex/claude/copilot/all.\n--dest overrides the destination; --dry-run previews; --uninstall removes the target skill. Installation is not required to create a team.",
            "team-agent install-skill --source \"$SKILL_DIR\" --target codex --dry-run\nteam-agent install-skill --source \"$SKILL_DIR\" --target codex", "Set SKILL_DIR to a verified directory and inspect the preview before installation. Do not overwrite unknown user files."),
        "claim-leader" => ("Acquire or refresh this terminal\'s leader binding and discovery entry.\n--confirm authorizes replacing a live leader on another terminal; this command never opens a provider.",
            "team-agent claim-leader --workspace . --json\nteam-agent claim-leader --workspace . --team help-demo --confirm --json", "Verify doctor findings and terminal ownership first. A refusal without confirmation is not successful registration."),
        "kiro" => ("Kiro leader launching is not admitted by this candidate. This entry returns the stable capability refusal kiro_leader_not_admitted (exit 1).\nNo native process, leader binding, attach or provider fallback is attempted. --help/-h is read-only and exits 0.",
            "team-agent kiro\nteam-agent kiro --json", "Use provider: kiro in a complete worker role source with team-agent start --from TEAMDIR; worker support does not grant Leader capability."),
        _ => ("Install the provider and complete native sign-in first. The current directory is the workspace.\nLaunch automatically incepts a leader when none is live; an existing live leader is preserved.\n--attach-existing is a claim-leader alias (no provider launch); --confirm authorizes preemption. --attach-session selects a verified session.\n--external-leader selects an external leader; --allow-nested-attach requires explicit authorization for nested terminals.\nArguments after -- pass through unchanged. Bare --help/-h displays this help without starting the provider.",
            "", "Prepare complete TEAM.md/roles with explicit user choices, then run team-agent start in the opened Leader's tool context, never an ordinary worker conversation."),
    };
    let examples = if matches!(spec.kind, CommandKind::LeaderPassthrough { .. }) {
        let native = name;
        if name == "pi" {
            "team-agent pi\nteam-agent pi -- --model openai-codex/gpt-6-luna\npi --help".to_string()
        } else {
            format!("team-agent {name}\nteam-agent {name} --help\n{native} --help")
        }
    } else {
        examples.to_string()
    };
    let scope = if name == "kiro" {
        "Use --json for the structured capability refusal. Native arguments and attach options cannot enable this capability."
    } else if matches!(spec.kind, CommandKind::LeaderPassthrough { .. }) {
        "Use --json for structured output. --workspace/--team are not launcher options here; they pass to the native provider."
    } else if name == "node" {
        "Use --json for structured output."
    } else if name == "leaders" {
        "Use --json for structured output; --workspace PATH limits discovery to one workspace."
    } else {
        "Use --json for structured output. --workspace selects the project; supported commands use --team to select the team."
    };
    let node = if super::node::accepts(name) { format!("{}\n", super::node::HELP) } else { String::new() };
    let mut out = format!(
        "Purpose:\n{}.\nUsage: {}\n\nOptions:\n{}\n{}\n{node}Examples:\n{}\n\nNext Action:\n{}",
        spec.summary, spec.usage, details, scope, examples, next
    );
    if name == "restart" {
        out.push_str("\nRestart forms: restart AGENT selects one registered agent (default session auto); use agent restart ID to disambiguate a same-named directory. Legacy bare or explicit-path restart retains preserve. New team restart defaults to auto. auto never means reset; native capability refusals remain authoritative. To intentionally discard one agent’s session, see team-agent agent reset --help.");
    }
    if name == "copilot" {
        out.push_str(
            "\nCopilot has no team-agent models entrypoint; consult native provider help.",
        );
    }
    out
}

fn emit_unknown_subcommand_usage(command: &str) -> ExitCode {
    emit_usage_error(&format!(
        "Unknown command: '{command}'. Use team-agent --help to list available commands."
    ));
    // E8 (N38): 错路引导 —— 拼写近似时建议最接近的真子命令(additive,不改既有 golden 行)。
    if let Some(suggestion) = nearest_subcommand(command) {
        eprintln!("Did you mean `{suggestion}`? See team-agent {suggestion} --help for examples.");
    }
    // 0.5.45 naming-addressing (RED-6): unknown subcommand exits 1
    // (Error), aligned with the family of typo refusals throughout
    // send/named. Pre-0.5.45 mapped to Usage (2) argparse-style; the
    // shared refusal shape ("typo diagnostic + advisory suggestion +
    // exit 1") is the invariant callers of `team-agent send` /
    // `--to-name` also see, so keeping unknown-subcommand at 2 was
    // internal drift.
    ExitCode::Error
}

/// 在已知子命令里找与 `input` 最接近的一个。0.5.45 naming-addressing
/// (design §3.2/§4.1) 抽公 shared `model::name_similarity` — 距离
/// 阈值与排序规则跟 CLI `--to-name` typo suggestion 走同一份纯函数,
/// 避免两套 fuzzy 逻辑漂移。既有 `statu -> status` 行为保留(RED-6
/// grep guard + prefix-hit priority)。
fn nearest_subcommand(input: &str) -> Option<&'static str> {
    use crate::model::name_similarity::{rank, Candidate};
    let candidates: Vec<Candidate<&'static str>> = COMMAND_SPECS
        .iter()
        .filter_map(|spec| {
            // Alias misspellings may match, but only canonical commands are offered.
            let target = super::spec::command_spec(super::intent::canonical_start_command(spec.name))?;
            target.suggestion_index.then_some(Candidate {
                // rank deduplicates before scoring: keep each alias match key distinct.
                match_key: spec.name.to_string(), stable_key: spec.name.to_string(), payload: target.name,
            })
        })
        .collect();
    rank(input, &candidates).into_iter().next()
}

fn emit_usage_error(message: &str) {
    eprintln!("Usage: team-agent <command>; list commands with team-agent --help");
    eprintln!("Error: {message}");
}

/// `install-skill` 参数(RED-1 根治:把 skill 安装单源收敛到二进制,install.mjs 调它)。
struct InstallSkillArgs {
    target: crate::packaging::SkillTarget,
    dest: Option<PathBuf>,
    dry_run: bool,
    /// `--uninstall`:删 target 的 skill 目标目录(单源,走同一 SkillTarget 表),不需 --source。
    uninstall: bool,
    source: Option<PathBuf>,
    json: bool,
}

fn install_skill_args(args: &[String]) -> Result<InstallSkillArgs, CliError> {
    let parsed = parse_args(args);
    // `--target` 复用 parse_args.targets(codex|claude|copilot|all,默认 all)。
    let target = match parsed.targets.as_deref() {
        None | Some("all") => crate::packaging::SkillTarget::All,
        Some("codex") => crate::packaging::SkillTarget::Codex,
        Some("claude") => crate::packaging::SkillTarget::Claude,
        Some("copilot") => crate::packaging::SkillTarget::Copilot,
        Some(other) => {
            return Err(CliError::Usage(format!(
                "invalid --target: {other} (choose from codex, claude, copilot, all)"
            )))
        }
    };
    let uninstall = args.iter().any(|a| a == "--uninstall");
    // `--source <dir>` 安装时必需(npm 包的 skills/team-agent;运行期无 CARGO_MANIFEST_DIR);
    // 卸载不需要。
    let source = flag_value(args, "--source").map(PathBuf::from);
    if !uninstall && source.is_none() {
        return Err(CliError::Usage("missing --source <skill dir>".to_string()));
    }
    let dest = flag_value(args, "--dest").map(PathBuf::from);
    let dry_run = args.iter().any(|a| a == "--dry-run");
    Ok(InstallSkillArgs {
        target,
        dest,
        dry_run,
        uninstall,
        source,
        json: parsed.json,
    })
}

/// 取 `--flag <value>` 的值(用于 install-skill 的 --source/--dest,parse_args 不覆盖的旗标)。
fn flag_value(args: &[String], flag: &str) -> Option<String> {
    for (index, argument) in args.iter().enumerate() {
        if argument == "--" { break; }
        if argument == flag { return args.get(index + 1).cloned(); }
        if let Some((key, value)) = argument.split_once('=') {
            if key == flag { return Some(value.to_string()); }
        }
    }
    None
}

/// `team-agent install-skill`(RED-1 单源):repo `skills/team-agent` → `~/.codex|.claude|.copilot`。
/// install.mjs 删 JS 拷贝逻辑、改调本命令(`--target all --source <pkg>/skills/team-agent`)。
fn cmd_install_skill(args: &InstallSkillArgs) -> Result<CmdResult, CliError> {
    // 卸载分支(单源:走同一 SkillTarget 表的 dest_dir;all → SINGLE_TARGETS 全集)。
    if args.uninstall {
        use crate::packaging::{checked_skill_dest, SkillTarget};
        if args.target == SkillTarget::All && args.dest.is_some() {
            return Err(CliError::Runtime("--dest cannot be combined with --target all".into()));
        }
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        let targets = match args.target {
            SkillTarget::All => SkillTarget::SINGLE_TARGETS.to_vec(),
            t => vec![t],
        };
        let mut removed: Vec<serde_json::Value> = Vec::new();
        for t in targets {
            if let Some(dest) = args.dest.as_deref().map(checked_skill_dest).transpose()
                .map_err(|e| CliError::Runtime(e.to_string()))?
                .or_else(|| t.dest_dir(&home)) {
                let existed = dest.0.exists();
                if existed && !args.dry_run {
                    std::fs::remove_dir_all(&dest.0)
                        .map_err(|e| CliError::Runtime(e.to_string()))?;
                }
                removed.push(serde_json::json!({
                    "target": t,
                    "dest": dest.0.to_string_lossy(),
                    "removed": existed,
                    "dry_run": args.dry_run,
                }));
            }
        }
        return Ok(CmdResult::from_json(
            serde_json::json!({"ok": true, "uninstalled": removed}),
            args.json,
        ));
    }
    let source = args
        .source
        .clone()
        .ok_or_else(|| CliError::Usage("missing --source <skill dir>".to_string()))?;
    let outcomes =
        crate::packaging::install::install_skill(&crate::packaging::SkillInstallOptions {
            target: args.target,
            dest: args.dest.clone(),
            dry_run: args.dry_run,
            source,
        })
        .map_err(|e| CliError::Runtime(e.to_string()))?;
    let installed: Vec<serde_json::Value> = outcomes
        .iter()
        .map(|o| {
            serde_json::json!({
                "target": o.target,
                "dest": o.dest.0.to_string_lossy(),
                "dry_run": o.dry_run,
                "removed_stale": o.removed_stale.len(),
            })
        })
        .collect();
    Ok(CmdResult::from_json(
        serde_json::json!({"ok": true, "installed": installed}),
        args.json,
    ))
}

fn resolve_path(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn emit_parser_usage(command: &str, args: &[String], error: &CliError) -> ExitCode {
    let json_output = super::arguments::has_flag(command, args, "--json");
    // Usage guidance never sends a user back to a retired verb.
    let command = match super::intent::canonical_start_command(command) {
        "takeover" | "attach-leader" => "claim-leader",
        "coordinator" => "schedule",
        "quick-start" => "start",
        "leader-prompt" => "leader-role",
        "shutdown" => "stop",
        "remove-agent" => "agent remove",
        "reset-agent" => "agent reset",
        "clone-agent" => "agent clone",
        "fork-agent" => "agent fork",
        other => other,
    };
    let help = if MachineCommand::parse(command).is_some() {
        "team-agent --help".to_string()
    } else {
        format!("team-agent {command} --help")
    };
    if json_output {
        let mut payload = error.to_payload(Path::new(""), command);
        payload.action = format!("Use {help} to correct the command arguments.");
        if let Ok(value) = serde_json::to_value(payload) {
            println!("{}", crate::redaction::redact_external_value(&value));
        }
    } else {
        eprintln!("error: {}\nUse {help}.", crate::redaction::redact_external_text(&error.to_string()));
    }
    ExitCode::Usage
}

fn emit_cli_error(command: &str, args: &[String], cwd: &Path, error: &CliError) -> ExitCode {
    if matches!(error, CliError::Usage(_)) { return emit_parser_usage(command, args, error); }
    let parsed = parse_args(args);
    let workspace = workspace(&parsed, cwd);
    let log_path = cli_error_log_path(&workspace);
    if let Some(parent) = log_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let normalized = normalize_cli_error(error);
    let payload_error = normalized.as_ref().unwrap_or(error);
    let safe_error = crate::redaction::redact_external_text(&payload_error.to_string());
    let _ = std::fs::write(&log_path, format!("{safe_error}\n"));
    let mut payload = payload_error.to_payload(&log_path, command);
    payload.error = safe_error;
    if let CliError::AddressRefusal { error, action, .. } = payload_error {
        if !super::arguments::has_flag(command, args, "--json") {
            payload.error = crate::redaction::redact_external_text(error);
            payload.action = action.clone();
        }
    } else if let Some(reason) = payload
        .error
        .strip_prefix("usage error: ")
        .unwrap_or(&payload.error)
        .strip_prefix("Error: ")
        .and_then(|text| text.split_once(':').map(|(reason, _)| reason))
    {
        if let Some(message) = super::named_address::human_address_reason(reason) {
            payload.error = message.to_string();
            payload.action = "Run team-agent status and use an agent name from the list. Select scope with --workspace/--team; diagnose channel issues with doctor.".to_string();
        }
    }
    if payload.error.contains("legacy contract store requires explicit migration") {
        if let Some((_, command)) = payload.error.split_once("; run ") {
            payload.action = format!("Run {command} during a maintenance window, then retry the selected operation.");
        }
    }
    if command_spec(command).is_some()
        && payload.action
            == "Run team-agent doctor --workspace . for the selected team, or inspect the error log shown here."
    {
        let mut doctor = format!(
            "team-agent doctor --workspace {}",
            super::shell_quote(&workspace.to_string_lossy())
        );
        if let Some(team) = parsed.team.as_deref() {
            doctor.push_str(&format!(" --team {}", super::shell_quote(team)));
        }
        payload.action = format!("Run {doctor} for the selected team, or inspect the error log shown here.");
    }
    payload.action = crate::redaction::redact_external_text(&payload.action);
    payload.log = crate::redaction::redact_external_text(&payload.log);
    payload.reason = payload
        .reason
        .map(|value| crate::redaction::redact_external_text(&value));
    payload.session_name = payload
        .session_name
        .map(|value| crate::redaction::redact_external_text(&value));
    payload.next_actions = payload.next_actions.map(|values| {
        values
            .into_iter()
            .map(|value| crate::redaction::redact_external_text(&value))
            .collect()
    });
    if super::arguments::has_flag(command, args, "--json") {
        if let Ok(value) = serde_json::to_value(payload) {
            println!("{value}");
        }
    } else {
        eprintln!("error: {}", payload.error);
        eprintln!("action: {}", payload.action);
        if matches!(payload_error, CliError::AddressRefusal { .. }) {
            eprintln!("log: {:?}", payload.log);
        } else {
            eprintln!("log: {}", payload.log);
        }
    }
    ExitCode::Error
}

fn normalize_cli_error(error: &CliError) -> Option<CliError> {
    match error {
        CliError::Runtime(message) => Some(CliError::Runtime(
            message
                .strip_prefix("validation error: ")
                .unwrap_or(message)
                .to_string(),
        )),
        _ => None,
    }
}

fn cli_error_log_path(workspace: &Path) -> PathBuf {
    let stamp = chrono::Utc::now().format("%Y%m%d-%H%M%S%.6f");
    workspace
        .join(".team")
        .join("logs")
        .join(format!("cli-error-{stamp}.log"))
}

#[derive(Debug, Default)]
struct ParsedArgs {
    positionals: Vec<String>,
    workspace: Option<PathBuf>,
    team: Option<String>,
    json: bool,
    yes: bool,
    name: Option<String>,
    team_id: Option<String>,
    targets: Option<String>,
    task: Option<String>,
    watch_result: bool,
    requires_ack: bool,
    no_ack: bool,
    no_wait: bool,
    timeout: Option<f64>,
    confirm_human: bool,
    detail: bool,
    summary: bool,
    allow_fresh: bool,
    session_converge_deadline_ms: Option<u64>,
    force: bool,
    discard_session: bool,
    role_file: Option<String>,
    as_agent: Option<String>,
    label: Option<String>,
    from_spec: bool,
    confirm: bool,
    limit: Option<usize>,
    gate: Option<String>,
    comms: bool,
    fix: bool,
    fix_schema: bool,
    cleanup_orphans: bool,
    once: bool,
    tick_interval: Option<f64>,
    status_value: Option<String>,
    search: Option<String>,
    file: Option<PathBuf>,
    stdin: bool,
    result: Option<String>,
    assignee: Option<String>,
    auth_mode: Option<String>,
    proxy_mode: Option<String>,
    pane: Option<String>,
    to_name: Option<String>,
    /// E7 (0.5.9 host-leader-registry-design §4.2): `send --to-leader NAME`
    /// resolves NAME through `~/.team-agent/leaders` to a canonical target
    /// (workspace, team_key) then delegates to the E6 leader delivery path.
    /// Mutually exclusive with `--to-name`, TARGET, `--pane`, and `--to`.
    to_leader: Option<String>,
    provider: Option<String>,
    socket: Option<String>,
    dialect: Option<String>,
    thread_id: Option<String>,
    message_id: Option<String>,
    mailbox: bool,
    report_status: Option<Vec<String>>,
    presentation_sink: Option<String>,
    message_class: Option<String>,
    case_id: Option<String>,
    content: Option<String>,
    primary_error: Option<String>,
    agent_id: Option<String>,
    task_id: Option<String>,
    result_json: Option<String>,
    /// 0.5.x Phase 1d Batch 2: quick-start `--backend <tmux|conpty>`.
    /// Raw string (validated at the quick-start builder); the factory
    /// enforces literal semantics.
    backend: Option<String>,
}

fn parse_args(args: &[String]) -> ParsedArgs {
    let mut expanded = Vec::new();
    let mut literal = false;
    for argument in args {
        if argument == "--" { literal = true; }
        if !literal && argument.starts_with("--") {
            if let Some((flag, value)) = argument.split_once('=') {
                expanded.extend([flag.to_string(), value.to_string()]);
                continue;
            }
        }
        expanded.push(argument.clone());
    }
    let args = expanded.as_slice();
    let mut parsed = ParsedArgs::default();
    let mut i = 0usize;
    while i < args.len() {
        let Some(arg) = args.get(i) else {
            break;
        };
        match arg.as_str() {
            "--" => {
                parsed.positionals.extend_from_slice(&args[i + 1..]);
                break;
            }
            "--workspace" => {
                parsed.workspace = next_arg(args, &mut i).map(PathBuf::from);
            }
            "--team" => parsed.team = next_arg(args, &mut i),
            "--json" => parsed.json = true,
            "--yes" => parsed.yes = true,
            "--name" => parsed.name = next_arg(args, &mut i),
            "--team-id" => parsed.team_id = next_arg(args, &mut i),
            "--targets" | "--target" | "--to" => parsed.targets = next_arg(args, &mut i),
            "--task" => parsed.task = next_arg(args, &mut i),
            "--report-status" => parsed.report_status = next_arg(args, &mut i)
                .map(|list| list.split(',').map(|word| word.trim().to_owned()).collect()),
            "--task-id" => parsed.task_id = next_arg(args, &mut i),
            "--agent-id" => parsed.agent_id = next_arg(args, &mut i),
            "--watch-result" => parsed.watch_result = true,
            "--requires-ack" => parsed.requires_ack = true,
            "--no-ack" => parsed.no_ack = true,
            "--no-wait" => parsed.no_wait = true,
            "--timeout" => {
                parsed.timeout = next_arg(args, &mut i).and_then(|v| v.parse::<f64>().ok())
            }
            "--confirm-human" => parsed.confirm_human = true,
            "--detail" => parsed.detail = true,
            "--summary" => parsed.summary = true,
            "--allow-fresh" => parsed.allow_fresh = true,
            "--session-converge-deadline" => {
                parsed.session_converge_deadline_ms =
                    next_arg(args, &mut i).and_then(|v| parse_seconds_ms(&v));
            }
            "--force" => parsed.force = true,
            "--backend" => parsed.backend = next_arg(args, &mut i),
            "--discard-session" => parsed.discard_session = true,
            "--role-file" => parsed.role_file = next_arg(args, &mut i),
            "--as" => parsed.as_agent = next_arg(args, &mut i),
            "--label" => parsed.label = next_arg(args, &mut i),
            "--from-spec" => parsed.from_spec = true,
            "--confirm" => parsed.confirm = true,
            "-n" | "--limit" => {
                parsed.limit = next_arg(args, &mut i).and_then(|v| v.parse::<usize>().ok())
            }
            // Only the inbox dispatcher uses these values (via flag_value).
            "--after" | "--wait" => i += 1,
            "--gate" => parsed.gate = next_arg(args, &mut i),
            "--comms" => parsed.comms = true,
            "--fix" => parsed.fix = true,
            "--fix-schema" => parsed.fix_schema = true,
            "--cleanup-orphans" => parsed.cleanup_orphans = true,
            "--once" => parsed.once = true,
            "--tick-interval" => {
                parsed.tick_interval = next_arg(args, &mut i).and_then(|v| v.parse::<f64>().ok())
            }
            "--status" => parsed.status_value = next_arg(args, &mut i),
            "--search" => parsed.search = next_arg(args, &mut i),
            "--file" => parsed.file = next_arg(args, &mut i).map(PathBuf::from),
            "--stdin" => parsed.stdin = true,
            "--result" => parsed.result = next_arg(args, &mut i),
            "--assignee" => parsed.assignee = next_arg(args, &mut i),
            "--auth-mode" => parsed.auth_mode = next_arg(args, &mut i),
            "--proxy-mode" => parsed.proxy_mode = next_arg(args, &mut i),
            "--pane" => parsed.pane = next_arg(args, &mut i),
            "--to-name" => parsed.to_name = next_arg(args, &mut i),
            "--to-leader" => parsed.to_leader = next_arg(args, &mut i),
            "--provider" => parsed.provider = next_arg(args, &mut i),
            "--socket" => parsed.socket = next_arg(args, &mut i),
            "--dialect" => parsed.dialect = next_arg(args, &mut i),
            "--thread-id" => parsed.thread_id = next_arg(args, &mut i),
            "--message-id" => parsed.message_id = next_arg(args, &mut i),
            "--mailbox" => parsed.mailbox = true,
            "--bare" => {},
            "--presentation-sink" => parsed.presentation_sink = next_arg(args, &mut i),
            "--message-class" => parsed.message_class = next_arg(args, &mut i),
            "--case-id" => parsed.case_id = next_arg(args, &mut i),
            "--content" => parsed.content = next_arg(args, &mut i),
            "--primary-error" => parsed.primary_error = next_arg(args, &mut i),
            "--result-json" => parsed.result_json = next_arg(args, &mut i),
            "-h" | "--help" => {}
            other if other.starts_with("--team=") => {
                parsed.team = Some(other.trim_start_matches("--team=").to_string());
            }
            other if other.starts_with("--proxy-mode=") => {
                parsed.proxy_mode = Some(other.trim_start_matches("--proxy-mode=").to_string());
            }
            other if other.starts_with("--pane=") => {
                parsed.pane = Some(other.trim_start_matches("--pane=").to_string());
            }
            other if other.starts_with("--to-name=") => {
                parsed.to_name = Some(other.trim_start_matches("--to-name=").to_string());
            }
            other if other.starts_with("--to-leader=") => {
                parsed.to_leader = Some(other.trim_start_matches("--to-leader=").to_string());
            }
            other if other.starts_with("--presentation-sink=") => {
                parsed.presentation_sink =
                    Some(other.trim_start_matches("--presentation-sink=").to_string());
            }
            other if other.starts_with("--message-class=") => {
                parsed.message_class =
                    Some(other.trim_start_matches("--message-class=").to_string());
            }
            other if other.starts_with("--case-id=") => {
                parsed.case_id = Some(other.trim_start_matches("--case-id=").to_string());
            }
            other if other.starts_with("--provider=") => {
                parsed.provider = Some(other.trim_start_matches("--provider=").to_string());
            }
            other if other.starts_with("--search=") => {
                parsed.search = Some(other.trim_start_matches("--search=").to_string());
            }
            other if other.starts_with("--socket=") => {
                parsed.socket = Some(other.trim_start_matches("--socket=").to_string());
            }
            other if other.starts_with("--thread-id=") => {
                parsed.thread_id = Some(other.trim_start_matches("--thread-id=").to_string());
            }
            other if other.starts_with('-') => {}
            other => parsed.positionals.push(other.to_string()),
        }
        i = i.saturating_add(1);
    }
    parsed
}

fn next_arg(args: &[String], index: &mut usize) -> Option<String> {
    *index = index.saturating_add(1);
    args.get(*index).cloned()
}

pub(super) fn parse_seconds_ms(raw: &str) -> Option<u64> {
    let seconds = raw.parse::<f64>().ok()?;
    if seconds.is_finite() && seconds >= 0.0 {
        Some((seconds * 1000.0).round() as u64)
    } else {
        None
    }
}


pub(super) fn explicit_path(value: &str) -> bool {
    value == "." || value == ".." || value.contains('/') || value.contains('\\')
        || Path::new(value).is_absolute()
        || (value.as_bytes().get(1) == Some(&b':') && value.as_bytes().first().is_some_and(u8::is_ascii_alphabetic))
}

fn checked_workspace(path: &Path, cwd: &Path) -> Result<PathBuf, CliError> {
    let path = resolve_cli_path(cwd, path);
    let canonical = std::fs::canonicalize(&path).map_err(|_| CliError::Usage(format!(
        "workspace does not exist or is unavailable: {}", path.display()
    )))?;
    if !canonical.is_dir() {
        return Err(CliError::Usage(format!("workspace is not a directory: {}", path.display())));
    }
    Ok(canonical)
}

/// The CLI itself can inherit the pane's unlinked cwd. Only an absolute,
/// schema-validated workspace can then supply a base for caller resolution.
fn unlinked_cwd_scope(command: &str, args: &[String]) -> Result<PathBuf, CliError> {
    let (command, args) = match (command, args) {
        ("agent", [sub, rest @ ..]) if sub == "add" => ("start", rest),
        ("agent" | "team", [sub, rest @ ..]) => (sub.as_str(), rest),
        _ => (command, args),
    };
    let command = super::intent::canonical_start_command(command);
    if !matches!(command, "start" | "stop" | "send" | "doctor" | "status") {
        return Err(CliError::Usage(
            "current directory unavailable; relaunch from an existing directory".into(),
        ));
    }
    let checked = super::arguments::parse(command, args)?;
    let Some(path) = checked.workspace().filter(|p| p.is_absolute()) else {
        return Err(CliError::Usage(
            "caller_cwd_unobservable: current directory unavailable after deletion or an external disk remount; pass an absolute --workspace or relaunch from the workspace".into(),
        ));
    };
    let workspace = checked_workspace(path, Path::new("."))?;
    // Keep relative inputs (role files, roster paths, etc.) relative to the
    // actual directory handle, never silently rebase them onto --workspace.
    if command != "send" {
        return Ok(PathBuf::from("."));
    }
    if parse_args(&checked.tokens)
        .file
        .is_some_and(|file| file.is_relative())
    {
        return Err(CliError::Usage(
            "current directory unavailable; use an absolute --file".into(),
        ));
    }
    Ok(workspace)
}

fn resolve_command_scope(command: &str, mut args: Vec<String>, cwd: &Path) -> Result<Vec<String>, CliError> {
    let mut selected = None;
    // An invalid diagnostic target is an L1 result, not a parser self-loop.
    // Explicit mutation/gate paths retain the existing workspace admission.
    let probe = command == "doctor" && !args.iter().any(|arg| {
        ["--fix", "--cleanup-orphans", "--gate", "--comms"].iter().any(|flag| arg.starts_with(flag))
    });
    for argument in &mut args {
        if argument == "--" { break; }
        if let Some(path) = argument.strip_prefix("--workspace=") {
            let canonical = if probe {
                let target = resolve_cli_path(cwd, Path::new(path));
                target.canonicalize().unwrap_or(target)
            } else { checked_workspace(Path::new(path), cwd)? };
            *argument = format!("--workspace={}", canonical.display());
            selected = Some(canonical);
        }
    }
    if command == "restart" {
        let index = args.iter().position(|arg| arg == "--")
            .and_then(|index| (index + 1 < args.len()).then_some(index + 1))
            .or_else(|| args.iter().position(|arg| !arg.starts_with('-')));
        if let Some(index) = index {
            if !explicit_path(&args[index]) {
                return Err(CliError::Usage("bare restart targets are ambiguous; use restart --workspace PATH or restart ./PATH for a team".to_string()));
            }
            let canonical = checked_workspace(Path::new(&args[index]), cwd)?;
            if selected.as_ref().is_some_and(|selected| selected != &canonical) {
                return Err(CliError::Usage("restart WORKSPACE conflicts with --workspace".to_string()));
            }
            args[index] = canonical.to_string_lossy().into_owned();
        }
    }
    Ok(args)
}

fn workspace(parsed: &ParsedArgs, cwd: &Path) -> PathBuf {
    parsed
        .workspace
        .clone()
        .unwrap_or_else(|| cwd.to_path_buf())
}

fn required_pos(parsed: &ParsedArgs, index: usize, name: &str) -> Result<String, CliError> {
    parsed
        .positionals
        .get(index)
        .cloned()
        .ok_or_else(|| CliError::Usage(format!("missing {name}")))
}

fn models_args(args: &[String]) -> Result<ModelsArgs, CliError> {
    let parsed = parse_args(args);
    let provider = parsed.provider.unwrap_or_else(|| "pi".to_string());
    if parsed.search.is_some() && !parsed.positionals.is_empty() {
        return Err(CliError::Usage(
            "models accepts either QUERY or --search TEXT, not both".to_string(),
        ));
    }
    let search = parsed
        .search
        .or_else(|| (!parsed.positionals.is_empty()).then(|| parsed.positionals.join(" ")))
        .filter(|query| !query.trim().is_empty());
    Ok(ModelsArgs {
        provider,
        search,
        json: parsed.json,
    })
}

fn resolve_cli_path(cwd: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    }
}

fn send_message(parsed: &ParsedArgs, cwd: &Path, start: usize) -> Result<Vec<String>, CliError> {
    use crate::leader::prompt;

    let words = &parsed.positionals[start..];
    let invalid = || CliError::Usage(prompt::TEXT_REQUIREMENT.into());
    let read = |source: &str, input: std::io::Result<String>| {
        input.map_err(|error| match error.kind() {
            ErrorKind::InvalidData => invalid(),
            _ => CliError::Usage(format!("cannot read {source}: {error}")),
        })
    };
    let message = match (parsed.file.as_deref(), parsed.stdin, words) {
        (None, false, [_, ..]) => words.to_vec(),
        (Some(path), false, []) => {
            let input = std::fs::read_to_string(resolve_cli_path(cwd, path));
            vec![read(&format!("--file {}", path.display()), input)?]
        }
        (None, true, []) => vec![read("--stdin", std::io::read_to_string(std::io::stdin().lock()))?],
        _ => {
            return Err(CliError::Usage(
                "Provide exactly one message source: MESSAGE..., --file PATH or --stdin".into(),
            ))
        }
    };
    let text = match message.as_slice() {
        [text] => text,
        _ => &message.join(" "),
    };
    if !prompt::valid_text(text) {
        return Err(invalid());
    }
    Ok(message)
}

pub(super) fn node_message(args: &[String], cwd: &Path) -> Result<String, CliError> {
    let parsed = parse_args(args);
    let start = usize::from(parsed.targets.is_none() && parsed.pane.is_none()
        && parsed.to_name.is_none() && parsed.to_leader.is_none());
    if parsed.positionals.len() < start {
        return Err(CliError::Usage("Provide a recipient agent name".into()));
    }
    Ok(send_message(&parsed, cwd, start)?.join(" "))
}

fn send_args(args: &[String], cwd: &Path) -> Result<SendArgs, CliError> {
    validate_send_flags(args)?;
    warn_send_legacy_delivery_flags(args);
    let parsed = parse_args(args);
    let positional_target = parsed.targets.is_none()
        && parsed.pane.is_none()
        && parsed.to_name.is_none()
        && parsed.to_leader.is_none();
    let message_start = usize::from(positional_target);
    let has_message = parsed.stdin || parsed.file.is_some() || parsed.positionals.len() > message_start;
    if positional_target && (parsed.positionals.is_empty() || !has_message) {
        return Err(CliError::Usage(
            "Provide a recipient agent name and task message, such as team-agent send worker 'Review the changes'".to_string(),
        ));
    }
    let target = if positional_target { parsed.positionals.first().cloned() } else { None };
    let message = if has_message {
        send_message(&parsed, cwd, message_start)?
    } else {
        // Preserve the address-specific missing-message refusal for flag recipients.
        Vec::new()
    };
    let workspace = workspace(&parsed, cwd);
    let (sender, bound_team) = trusted_cli_sender(cwd, &workspace, parsed.team.as_deref(),
        target.as_deref().or(parsed.to_name.as_deref()).or(parsed.targets.as_deref()))?;
    let presentation_value = if parsed.presentation_sink.is_some()
        || parsed.message_class.is_some()
        || parsed.case_id.is_some()
    {
        Some(serde_json::json!({
            "sink": parsed.presentation_sink.clone(),
            "class": parsed.message_class.clone(),
            "case_id": parsed.case_id.clone(),
        }))
    } else {
        None
    };
    let mailbox_value = parsed.mailbox.then(|| serde_json::json!(true));
    let normalized = crate::messaging::presentation::normalize_send_presentation(
        mailbox_value.as_ref(),
        presentation_value.as_ref(),
    )
    .map_err(|error| CliError::Usage(format!("invalid send routing: {error}")))?;
    if normalized.deprecation.is_some() {
        eprintln!("Warning: legacy send settings are deprecated. Use team-agent send <agent> 'task message'; add --mailbox for storage without injection.");
    }
    let team = parsed.team.or(bound_team);
    Ok(SendArgs {
        target,
        message,
        targets: parsed.targets,
        workspace,
        team,
        task: parsed.task,
        sender,
        no_ack: false,
        no_wait: true,
        watch_result: false,
        timeout: 0.0,
        confirm_human: false,
        json: parsed.json,
        message_id: parsed.message_id,
        presentation: normalized.request,
        pane: parsed.pane.clone(),
        to_name: parsed.to_name.clone(),
        to_leader: parsed.to_leader.clone(),
    })
}

fn trusted_cli_sender(
    cwd: &Path,
    workspace: &Path,
    team: Option<&str>,
    target: Option<&str>,
) -> Result<(TrustedSender, Option<String>), CliError> {
    let destination = crate::model::paths::canonical_run_workspace(workspace)
        .map_err(|e| CliError::Usage(e.to_string()))?;
    if crate::state::node_owner::caller().is_some() { return Ok((TrustedSender::operator(), None)); }
    let (source, caller) = send::resolve_caller(cwd, &destination, false)?;
    if let Some(member) = &caller.member {
        // Keep the original seat until each address has selected its own team.
        return Ok((TrustedSender::seat(&member.agent, &source, &member.team), None));
    }
    let qualified = target
        .and_then(|t| crate::messaging::parse_logical_address(t).ok())
        .and_then(|address| match address.target {
            crate::messaging::LogicalAddressTarget::TeamEntity { team, .. } => Some(team),
            _ => None,
        });
    let selected = team.or(qualified.as_deref());
    let leader = caller
        .leaders
        .iter()
        .find(|leader| Some(leader.team.as_str()) == selected);
    let leader = leader.or_else(|| {
        caller
            .leaders
            .first()
            .filter(|_| caller.managed_team.is_some() || caller.leaders.len() == 1)
    });
    if let Some(leader) = leader {
        let sender = TrustedSender::from_runtime_identity_with_source(
            crate::model::ids::AgentId::new("leader"),
            source.display(),
            &leader.team,
        );
        return Ok((
            sender,
            (source == destination).then(|| leader.team.clone()),
        ));
    }
    Ok((TrustedSender::operator(), None))
}

fn warn_send_legacy_delivery_flags(args: &[String]) {
    const FLAGS: &[&str] = &[
        "--watch-result",
        "--requires-ack",
        "--no-ack",
        "--no-wait",
        "--timeout",
        "--confirm-human",
    ];
    let spec = command_spec("send");
    let sunset = spec
        .and_then(|spec| spec.sunset)
        .unwrap_or("a future compatibility release");
    let action = spec.and_then(|spec| spec.action).unwrap_or(
        "Use team-agent send <agent> 'task message'; select scope with --workspace/--team",
    );
    for flag in FLAGS {
        if args
            .iter()
            .take_while(|arg| arg.as_str() != "--")
            .any(|arg| arg == flag || arg.starts_with(&format!("{flag}=")))
        {
            eprintln!(
                "Warning: {flag} is deprecated and will be removed in {sunset}. Next: {action}"
            );
        }
    }
}

fn validate_send_flags(args: &[String]) -> Result<(), CliError> {
    super::arguments::parse("send", args).map(|_| ())
}

/// Stage 4 of identity-boundary unified plan (architect direction
/// 2026-06-24, .team/artifacts/identity-boundary-unified-plan.md §2 Stage
/// 4): destructive command ambiguity gate. When the workspace has 2+
/// alive teams and the caller did not pass `--team`, refuse with a
/// usage error listing the candidates so the operator picks explicitly.
/// Single-team workspaces (the 0.4.x baseline) are unaffected — the
/// `CommandScope::resolve` helper returns `Resolved` and this function
/// is a no-op.
pub(super) fn refuse_if_multi_alive_team_missing_scope(
    command: &str,
    workspace: &Path,
    requested_team: Option<&str>,
) -> Result<(), CliError> {
    let scope = crate::state::paths::CommandScope::resolve(workspace, requested_team);
    if scope.is_ambiguous() {
        let candidates = scope.candidates().join(", ");
        return Err(CliError::Usage(format!(
            "{command}: workspace has multiple alive teams ({candidates}); \
             pass `--team <key>` to choose one (refusing to default to any \
             single team — Stage 4 identity-boundary contract)"
        )));
    }
    Ok(())
}

fn status_args(args: &[String], cwd: &Path) -> StatusArgs {
    let parsed = parse_args(args);
    StatusArgs {
        agent: parsed.positionals.first().cloned(),
        workspace: workspace(&parsed, cwd),
        detail: parsed.detail,
        summary: parsed.summary,
        json: parsed.json,
        team: parsed.team,
    }
}

fn wait_args(args: &[String], cwd: &Path) -> Result<WaitArgs, CliError> {
    let parsed = parse_args(args);
    let workspace = workspace(&parsed, cwd);
    Ok(WaitArgs {
        task_id: parsed
            .task
            .ok_or_else(|| CliError::Usage("wait requires --task <id>".to_string()))?,
        workspace,
        json: parsed.json,
    })
}

fn approvals_args(args: &[String], cwd: &Path) -> ApprovalsArgs {
    let parsed = parse_args(args);
    ApprovalsArgs {
        agent: parsed.positionals.first().cloned(),
        workspace: workspace(&parsed, cwd),
        json: parsed.json,
        team: parsed.team,
    }
}

fn inbox_args(args: &[String], cwd: &Path) -> Result<InboxArgs, CliError> {
    if args
        .iter()
        .any(|arg| arg == "--since" || arg.starts_with("--since="))
    {
        return Err(CliError::Usage(
            "inbox only supports -n/--limit; --since is not supported".to_string(),
        ));
    }
    let parsed = parse_args(args);
    Ok(InboxArgs {
        agent: required_pos(&parsed, 0, "agent")?,
        workspace: workspace(&parsed, cwd),
        limit: parsed.limit.unwrap_or(3),
        json: parsed.json,
        team: parsed.team,
    })
}

fn claim_leader_args(args: &[String], cwd: &Path) -> ClaimLeaderArgs {
    let parsed = parse_args(args);
    ClaimLeaderArgs {
        workspace: workspace(&parsed, cwd),
        team: parsed.team,
        confirm: parsed.confirm,
        json: parsed.json,
        detail: parsed.detail,
    }
}


fn attach_app_server_leader_args(
    args: &[String],
    cwd: &Path,
) -> Result<AttachAppServerLeaderArgs, CliError> {
    let parsed = parse_args(args);
    Ok(AttachAppServerLeaderArgs {
        confirm: parsed.confirm,
        workspace: workspace(&parsed, cwd),
        team: parsed.team,
        socket: parsed
            .socket
            .filter(|socket| !socket.is_empty())
            .ok_or_else(|| CliError::Usage("missing --socket".to_string()))?,
        thread_id: parsed
            .thread_id
            .filter(|thread_id| !thread_id.is_empty())
            .ok_or_else(|| CliError::Usage("missing --thread-id".to_string()))?,
        json: parsed.json,
    })
}

fn restart_args(args: &[String], cwd: &Path) -> Result<RestartArgs, CliError> {
    let parsed = parse_args(args);
    let workspace = if let Some(path) = parsed.positionals.first() {
        if !explicit_path(path) {
            return Err(CliError::Usage("bare restart targets are ambiguous; use restart --workspace PATH or restart ./PATH for a team".to_string()));
        }
        resolve_cli_path(cwd, Path::new(path))
    } else { workspace(&parsed, cwd) };
    Ok(RestartArgs {
        workspace,
        team: parsed.team,
        allow_fresh: parsed.allow_fresh,
        session_converge_deadline_ms: parsed.session_converge_deadline_ms,
        json: parsed.json,
        detail: parsed.detail,
    })
}

// Keep strict role CLI parsing separate from the legacy shared parser.
pub(super) fn intent_source_workspace(source: &Path, cwd: &Path) -> Result<PathBuf, CliError> {
    let source = resolve_cli_path(cwd, source);
    // Preserve source-scope inference without the retired quick-start parser.
    Ok(source.ancestors()
        .find(|ancestor| ancestor.file_name().and_then(|name| name.to_str()) == Some(".team"))
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .or_else(|| source.join("TEAM.md").is_file().then(|| source.clone()))
        .unwrap_or_else(|| cwd.to_path_buf()))
}

pub(super) fn intent_role_patch(args: &[String]) -> Result<crate::lifecycle::role_config::RoleConfigPatch, CliError> {
    role_agent_args(args).map(|(_, patch)| patch)
}

fn guard_alias(command: &str, args: &[String], cwd: &Path) -> Option<CmdResult> {
    let parsed = parse_args(args);
    crate::state::node_owner::guard(&workspace(&parsed, cwd), parsed.team.as_deref(), command != "stop-agent")
        .map(|value| CmdResult::from_json(value, parsed.json))
}

/// Explicit object aliases reuse the same syntax checks, typed builders and handlers.
pub(super) fn intent_alias(command: &str, args: &[String], cwd: &Path) -> Result<CmdResult, CliError> {
    let mut checked = prepare_control_args(command, args, cwd)?;
    if checked.help { return Ok(CmdResult::human(command_help(Some(command)))); }
    for token in &mut checked.tokens {
        if let Some(path) = token.strip_prefix("--role-file=") {
            let path = Path::new(path);
            let path = if path.is_absolute() { path.to_path_buf() } else { cwd.join(path) };
            let path = path.canonicalize().map_err(|e| CliError::Usage(format!("invalid explicit role file: {e}")))?;
            *token = format!("--role-file={}", path.display());
        }
    }
    let args = checked.tokens.as_slice();
    if command != "status" {
        if let Some(refused) = guard_alias(command, args, cwd) { return Ok(refused); }
    }
    match command {
        "status" => {
            let parsed = status_args(args, cwd);
            cmd_status_for_team(&parsed, parsed.team.as_deref())
        }
        "remove-agent" => cmd_remove_agent(&remove_agent_args(args, cwd)?),
        "reset-agent" => cmd_reset_agent(&reset_agent_args(args, cwd)?),
        "clone-agent" => cmd_clone_agent(&clone_agent_args(args, cwd)?),
        "fork-agent" => cmd_fork_agent(&fork_agent_args(args, cwd)?),
        _ => Err(CliError::Usage("unsupported lifecycle alias".into())),
    }
}

fn role_agent_args(
    args: &[String],
) -> Result<(ParsedArgs, crate::lifecycle::role_config::RoleConfigPatch), CliError> {
    let mut role = crate::lifecycle::role_config::RoleConfigPatch::default();
    let mut forwarded = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    let mut index = 0;
    while index < args.len() {
        let argument = &args[index];
        if !argument.starts_with('-') {
            forwarded.push(argument.clone());
            index += 1;
            continue;
        }
        let (flag, inline) = argument
            .split_once('=')
            .map_or((argument.as_str(), None), |(key, value)| (key, Some(value)));
        if !seen.insert(flag.to_string()) {
            return Err(CliError::Usage(format!("duplicate {flag}")));
        }
        if matches!(flag, "--json" | "--allow-fresh" | "--force") {
            if inline.is_some() {
                return Err(CliError::Usage(format!("unsupported option: {argument}")));
            }
            forwarded.push(flag.to_string());
            index += 1;
            continue;
        }
        if !matches!(
            flag,
            "--provider"
                | "--model"
                | "--effort"
                | "--bypass"
                | "--cli-args"
                | "--role"
                | "--profile"
                | "--workspace"
                | "--team"
                | "--role-file"
        ) || flag == "--role-file"
        {
            return Err(CliError::Usage(format!("unknown option: {flag}")));
        }
        let value = if let Some(value) = inline {
            value.to_string()
        } else {
            index += 1;
            args.get(index)
                .filter(|value| flag == "--role" || !value.starts_with("--"))
                .ok_or_else(|| CliError::Usage(format!("missing value for {flag}")))?
                .clone()
        };
        if value.trim().is_empty() {
            return Err(CliError::Usage(format!("empty value for {flag}")));
        }
        match flag {
            "--provider" => {
                // A contract name is written as the leaf's public name (`agent` →
                // `cursor`, `codex_cli` → `codex`); it declares the same leaf.
                #[cfg(unix)]
                let contract = crate::contract_runtime::registry::declared(&value)
                    .map(crate::contract_runtime::registry::public_name);
                #[cfg(not(unix))]
                let contract: Option<&str> = None;
                let provider = match contract {
                    Some(id) => id,
                    None => crate::provider::wire::provider_wire(
                        crate::provider::wire::parse_provider(&value)
                            .ok_or_else(|| CliError::Usage(format!("unknown provider: {value}")))?,
                    ),
                };
                role.provider = Some(provider.to_string());
            }
            "--bypass" => {
                role.bypass = Some(match value.as_str() {
                    "true" => true,
                    "false" => false,
                    _ => return Err(CliError::Usage("--bypass requires true or false".into())),
                })
            }
            "--model" => role.model = Some(value),
            "--effort" => {
                if crate::model::enums::ProviderEffort::parse(&value).is_none() {
                    return Err(CliError::Usage(format!("unknown effort: {value}")));
                }
                role.effort = Some(value);
            }
            "--role" => role.prompt = Some(value),
            "--profile" => role.profile = Some(value),
            "--cli-args" => role.cli_args = Some(crate::pi_args::parse(&value).map_err(CliError::Usage)?),
            _ => {
                forwarded.push(flag.to_string());
                forwarded.push(value);
            }
        }
        index += 1;
    }
    let parsed = parse_args(&forwarded);
    if parsed.positionals.len() != 1 {
        return Err(CliError::Usage(
            if parsed.positionals.is_empty() {
                "missing agent"
            } else {
                "expected exactly one agent id"
            }
            .into(),
        ));
    }
    Ok((parsed, role))
}

#[cfg(test)]
mod role_cli_tests {
    use super::*;
    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_string()).collect()
    }


    #[cfg(unix)]
    #[test]
    fn provider_accepts_contract_names_as_their_leaf_id() -> crate::TestResult {
        for (name, leaf) in [
            ("cursor", "cursor"), ("cursor-agent", "cursor"), ("agent", "cursor"),
            ("cursor_agent", "cursor"), ("kiro", "kiro"),
            // Codex and Grok Build keep their public command names, which
            // declare the leaf.
            ("codex", "codex"), ("codex_cli", "codex"), ("codex-cli", "codex"),
            ("codex_tui", "codex"), ("grok", "grok"), ("grok_build", "grok"),
        ] {
            let (_, patch) = role_agent_args(
                &strings(&["w", "--provider", name, "--bypass", "true"]),
            ).map_err(|error| format!("{name}: {error}"))?;
            assert_eq!(patch.provider.as_deref(), Some(leaf), "{name}");
        }
        assert!(role_agent_args(&strings(&["w", "--provider", "Cursor", "--bypass", "true"])).is_err());
        Ok(())
    }

    #[test]
    fn role_options_accept_bypass_true_false_or_omission_for_every_provider() -> crate::TestResult {
        for &provider in crate::provider::wire::all_providers() {
            let provider = crate::provider::wire::provider_wire(provider);
            let (_, patch) = role_agent_args(&strings(&["w", "--provider", provider]))?;
            assert_eq!(patch.bypass, None);
            for bypass in ["true", "false"] {
                let (_, patch) = role_agent_args(
                    &strings(&["w", "--provider", provider, "--bypass", bypass]),
                )?;
                assert_eq!(patch.bypass, Some(bypass == "true"));
            }
        }
        Ok(())
    }

    #[test]
    fn strict_role_options_reject_ambiguous_values() -> crate::TestResult {
        for args in [
            vec!["w", "--bypass"],
            vec!["w", "--bypass", "yes"],
            vec!["w", "--no-bypass"],
            vec!["w", "--bypass", "true", "--bypass=false"],
            vec!["w", "--unknown", "x"],
            vec!["w", "extra"],
        ] {
            assert!(role_agent_args(&strings(&args)).is_err());
        }
        let (_, patch) = role_agent_args(&strings(&["w"]))?;
        assert_eq!(
            patch,
            crate::lifecycle::role_config::RoleConfigPatch::default()
        );
        Ok(())
    }
}



fn stop_agent_args(args: &[String], cwd: &Path) -> Result<StopAgentArgs, CliError> {
    let parsed = parse_args(args);
    let (workspace, team) = crate::state::selector::seat_input_scope(&workspace(&parsed, cwd), parsed.team.as_deref())?;
    Ok(StopAgentArgs {
        agent: required_pos(&parsed, 0, "agent")?,
        workspace,
        team,
        json: parsed.json,
    })
}

fn reset_agent_args(args: &[String], cwd: &Path) -> Result<ResetAgentArgs, CliError> {
    let parsed = parse_args(args);
    let agent = required_pos(&parsed, 0, "agent")?;
    if !parsed.discard_session {
        return Err(CliError::Usage(
            "missing --discard-session; add this option only after explicit authorization to discard the saved session association".to_string(),
        ));
    }
    let (workspace, team) = crate::state::selector::seat_input_scope(&workspace(&parsed, cwd), parsed.team.as_deref())?;
    refuse_if_multi_alive_team_missing_scope("reset-agent", &workspace, team.as_deref())?;
    Ok(ResetAgentArgs {
        agent,
        workspace,
        team,
        discard_session: parsed.discard_session,
        json: parsed.json,
    })
}


fn fork_agent_args(args: &[String], cwd: &Path) -> Result<ForkAgentArgs, CliError> {
    let parsed = parse_args(args);
    Ok(ForkAgentArgs {
        source_agent: required_pos(&parsed, 0, "source_agent")?,
        workspace: workspace(&parsed, cwd),
        team: parsed.team,
        as_agent: parsed
            .as_agent
            .ok_or_else(|| CliError::Usage("missing --as".to_string()))?,
        label: parsed.label,
        json: parsed.json,
    })
}

fn clone_agent_args(args: &[String], cwd: &Path) -> Result<CloneAgentArgs, CliError> {
    let parsed = parse_args(args);
    Ok(CloneAgentArgs {
        source_agent: required_pos(&parsed, 0, "source_agent")?,
        workspace: workspace(&parsed, cwd),
        team: parsed.team,
        as_agent: parsed
            .as_agent
            .ok_or_else(|| CliError::Usage("missing --as".to_string()))?,
        label: parsed.label,
        json: parsed.json,
    })
}

fn remove_agent_args(args: &[String], cwd: &Path) -> Result<RemoveAgentArgs, CliError> {
    let parsed = parse_args(args);
    let agent = required_pos(&parsed, 0, "agent")?;
    let (workspace, team) = crate::state::selector::seat_input_scope(&workspace(&parsed, cwd), parsed.team.as_deref())?;
    refuse_if_multi_alive_team_missing_scope("remove-agent", &workspace, team.as_deref())?;
    Ok(RemoveAgentArgs {
        agent,
        workspace,
        team,
        from_spec: parsed.from_spec,
        confirm: parsed.confirm,
        force: parsed.force,
        json: parsed.json,
    })
}

fn doctor_args(args: &[String], cwd: &Path) -> DoctorArgs {
    let parsed = parse_args(args);
    DoctorArgs {
        spec: parsed.positionals.first().map(PathBuf::from),
        workspace: workspace(&parsed, cwd),
        gate: doctor_gate(parsed.gate.as_deref()),
        comms: parsed.comms,
        team: parsed.team,
        fix: parsed.fix,
        fix_schema: parsed.fix_schema,
        cleanup_orphans: parsed.cleanup_orphans,
        confirm: parsed.confirm,
        json: parsed.json,
    }
}

fn doctor_gate(raw: Option<&str>) -> Option<DoctorGate> {
    match raw {
        Some("orphans") => Some(DoctorGate::Orphans),
        Some("comms") => Some(DoctorGate::Comms),
        Some(other) => Some(DoctorGate::Unknown(other.to_string())),
        None => None,
    }
}

fn leaders_args(args: &[String], cwd: &Path) -> Result<LeadersArgs, CliError> {
    let mut workspace = None;
    let mut view = None;
    let mut query = None;
    let mut prune = false;
    let mut dry_run = false;
    let mut json = false;
    let mut i = 0usize;
    while i < args.len() {
        let arg = &args[i];
        match arg.as_str() {
            "--json" => json = true,
            value if value.starts_with("--workspace=") => {
                let path = cwd.join(&value["--workspace=".len()..]);
                workspace = Some(path.canonicalize().unwrap_or(path));
            }
            "--all" => {
                if view.replace(LeadersView::All).is_some() {
                    return Err(CliError::Usage(
                        "leaders accepts only one of --all or --stale".to_string(),
                    ));
                }
            }
            "--stale" => {
                if view.replace(LeadersView::Stale).is_some() {
                    return Err(CliError::Usage(
                        "leaders accepts only one of --all or --stale".to_string(),
                    ));
                }
            }
            "--prune" => {
                if prune {
                    return Err(CliError::Usage(
                        "leaders accepts --prune at most once".to_string(),
                    ));
                }
                prune = true;
            }
            "--dry-run" => dry_run = true,
            "--" => {
                if let Some(value) = args.get(i + 1) {
                    if query.replace(value.clone()).is_some() {
                        return Err(CliError::Usage("leaders accepts only one QUERY or --search TEXT".into()));
                    }
                }
                break;
            }
            "--search" => {
                let Some(value) = args.get(i.saturating_add(1)) else {
                    return Err(CliError::Usage(
                        "leaders --search requires TEXT".to_string(),
                    ));
                };
                if value.starts_with('-') {
                    return Err(CliError::Usage(
                        "leaders --search requires TEXT".to_string(),
                    ));
                }
                i = i.saturating_add(1);
                if query.replace(value.clone()).is_some() {
                    return Err(CliError::Usage(
                        "leaders accepts only one QUERY or --search TEXT".to_string(),
                    ));
                }
            }
            value if value.starts_with("--search=") => {
                let value = value["--search=".len()..].to_string();
                if query.replace(value).is_some() {
                    return Err(CliError::Usage(
                        "leaders accepts only one QUERY or --search TEXT".to_string(),
                    ));
                }
            }
            value if value.starts_with('-') => {
                return Err(CliError::Usage(format!(
                    "unknown leaders argument: {value}"
                )))
            }
            value => {
                if query.replace(value.to_string()).is_some() {
                    return Err(CliError::Usage(
                        "leaders accepts only one QUERY or --search TEXT".to_string(),
                    ));
                }
            }
        }
        i = i.saturating_add(1);
    }
    if query
        .as_deref()
        .is_some_and(|value| value.trim().is_empty())
    {
        return Err(CliError::Usage("leaders QUERY cannot be blank".to_string()));
    }
    if prune && view.is_some() {
        return Err(CliError::Usage(
            "leaders --prune cannot be combined with --all or --stale".to_string(),
        ));
    }
    if prune && query.is_some() {
        return Err(CliError::Usage(
            "leaders --prune cannot be combined with QUERY or --search".to_string(),
        ));
    }
    if dry_run && !prune {
        return Err(CliError::Usage(
            "leaders --dry-run requires --prune".to_string(),
        ));
    }
    Ok(LeadersArgs {
        workspace,
        view: view.unwrap_or(LeadersView::Live),
        query,
        prune,
        dry_run,
        json,
    })
}

fn profile_args(args: &[String], cwd: &Path) -> Result<ProfileArgs, CliError> {
    let parsed = parse_args(args);
    let workspace = resolve_cli_path(cwd, &workspace(&parsed, cwd));
    Ok(ProfileArgs {
        command: required_pos(&parsed, 0, "profile command")?,
        name: required_pos(&parsed, 1, "profile name")?,
        workspace: resolve_path(&workspace),
        team: parsed.team,
        auth_mode: parsed.auth_mode,
        proxy_mode: parsed.proxy_mode,
        json: parsed.json,
    })
}

fn human_value(value: &Value) -> String {
    match value {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        Value::Array(_) | Value::Object(_) => json_dumps_like(value),
    }
}

fn json_dumps_like(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => match serde_json::to_string(s) {
            Ok(text) => text,
            Err(_) => "\"\"".to_string(),
        },
        Value::Array(arr) => {
            let inner = arr
                .iter()
                .map(json_dumps_like)
                .collect::<Vec<_>>()
                .join(", ");
            format!("[{inner}]")
        }
        Value::Object(obj) => {
            let inner = obj
                .iter()
                .map(|(k, v)| {
                    format!(
                        "{}: {}",
                        json_dumps_like(&Value::String(k.clone())),
                        json_dumps_like(v)
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            format!("{{{inner}}}")
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    #[test]
    fn coordinator_is_retired_before_help_arguments_or_workspace_access() {
        let dir = tmp_workspace();
        assert!(MachineCommand::parse("coordinator").is_none());
        for args in [
            vec![],
            vec!["--json"],
            vec!["run"],
            vec!["start", "--json"],
            vec!["--help"],
            vec!["status", "--detail"],
            vec!["--no-such-flag"],
        ] {
            let args: Vec<String> = args.into_iter().map(str::to_string).collect();
            let error = super::dispatch("coordinator", &args, &dir).unwrap_err();
            assert!(matches!(error, CliError::Usage(_)), "{error:?}");
            assert!(error.to_string().contains("retired"));
            assert!(error.to_string().contains("schedule"));
            let argv = [vec!["coordinator".to_string()], args].concat();
            assert_eq!(super::run(&argv, &dir), ExitCode::Usage);
            assert!(!dir.join(".team").exists());
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn retired_quick_start_refuses_before_scope_or_effects() {
        let root = std::env::temp_dir().join(format!("retired-quick-start-{}", std::process::id()));
        let workspace = root.join("must-not-exist");
        assert!(!workspace.exists());
        let args = vec![root.join("roles").to_string_lossy().into_owned(),
            "--workspace".into(), workspace.to_string_lossy().into_owned(),
            "--team".into(), "x".into(), "--yes".into(), "--json".into()];
        let error = super::dispatch("quick-start", &args, &root).unwrap_err();
        assert!(matches!(error, CliError::Usage(_)), "{error:?}");
        assert!(error.to_string().contains("retired") && error.to_string().contains("start --from"));
        let argv = [vec!["quick-start".into()], args].concat();
        assert_eq!(super::run(&argv, &root), ExitCode::Usage);
        assert!(!workspace.exists() && !root.join(".team").exists());
        assert!(!super::default_help().contains("quick-start"));
        assert!(command_spec("quick-start").is_none());
    }

    #[test]
    fn retired_leader_commands_refuse_before_scope_or_retirement() {
        let root = std::env::temp_dir().join(format!("retired-leader-{}", std::process::id()));
        let workspace = root.join("must-not-exist");
        let args = vec!["--workspace".into(), workspace.to_string_lossy().into_owned(), "--confirm".into(), "--json".into()];
        for command in ["attach-leader", "takeover"] {
            let error = super::dispatch(command, &args, &root).unwrap_err().to_string();
            assert!(error.contains("retired") && error.contains("claim-leader"), "{error}");
            assert!(!workspace.exists());
        }
    }

    #[test]
    fn retired_leader_commands_are_absent_from_help_and_catalog() {
        let help = super::default_help();
        assert!(help.contains("automatically binds"));
        assert!(help.contains("claim-leader"));
        for retired in ["attach-leader", "takeover"] {
            assert!(!help.contains(retired), "{help}");
            assert!(super::command_spec(retired).is_none());
        }
    }

    use super::*;

    fn tmp_workspace() -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static CTR: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "ta-cli-emit-test-{}-{}",
            std::process::id(),
            CTR.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn cli_argv(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    fn visible_help_commands(help: &str) -> Vec<String> {
        help.lines()
            .filter_map(|line| {
                let trimmed = line.strip_prefix("  ")?;
                if trimmed.starts_with("team-agent ") || trimmed.starts_with(char::is_whitespace) {
                    return None;
                }
                let command = trimmed.split_whitespace().next()?;
                (command.chars().next()?.is_ascii_lowercase()
                    && command
                        .chars()
                        .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-'))
                .then(|| command.to_string())
            })
            .collect()
    }

    #[test]
    fn leaders_parser_supports_views_and_search() {
        let parsed = leaders_args(
            &cli_argv(&["--all", "--search", "Wiki", "--json"]),
            Path::new("."),
        )
        .unwrap();
        assert_eq!(parsed.view, LeadersView::All);
        assert_eq!(parsed.query.as_deref(), Some("Wiki"));
        assert!(!parsed.prune);
        assert!(!parsed.dry_run);
        assert!(parsed.json);
    }

    #[test]
    fn leaders_parser_rejects_invalid_search_and_prune_combinations() {
        for args in [
            cli_argv(&["one", "two"]),
            cli_argv(&["one", "--search", "two"]),
            cli_argv(&["--search", "   "]),
            cli_argv(&["--dry-run"]),
            cli_argv(&["--prune", "--stale"]),
            cli_argv(&["--prune", "--search", "x"]),
        ] {
            assert!(
                leaders_args(&args, Path::new(".")).is_err(),
                "args={args:?}"
            );
        }
    }

    #[test]
    fn command_specs_have_unique_names() {
        let mut names = std::collections::BTreeSet::new();
        for spec in COMMAND_SPECS {
            assert!(
                names.insert(spec.name),
                "duplicate command spec `{}`",
                spec.name
            );
        }
    }

    #[test]
    fn all_dispatch_kinds_have_exactly_one_spec() {
        let kinds = &[
            DispatchKind::Start,
            DispatchKind::Stop,
            DispatchKind::Team,
            DispatchKind::Agent,
            DispatchKind::Send,
            DispatchKind::Schedule,
            DispatchKind::Migrate,
            DispatchKind::Status,
            DispatchKind::Models,
            DispatchKind::KiroLeader,
            DispatchKind::Inbox,
            DispatchKind::Locate,
            DispatchKind::Restart,
            DispatchKind::AddAgent,
            DispatchKind::StartAgent,
            DispatchKind::StopAgent,
            DispatchKind::ResetAgent,
            DispatchKind::CloneAgent,
            DispatchKind::ForkAgent,
            DispatchKind::RemoveAgent,
            DispatchKind::Leaders,
            DispatchKind::Doctor,
            DispatchKind::Approvals,
            DispatchKind::Route,
            DispatchKind::LeaderRole,
            DispatchKind::Profile,
            DispatchKind::InstallSkill,
            DispatchKind::ClaimLeader,
        ];
        for kind in kinds {
            let count = COMMAND_SPECS
                .iter()
                .filter(|spec| spec.kind == CommandKind::Dispatch(*kind))
                .count();
            assert_eq!(
                count, 1,
                "dispatch kind `{kind:?}` must appear in exactly one CommandSpec"
            );
        }
    }

    #[test]
    fn known_command_gate_uses_specs() {
        for spec in COMMAND_SPECS.iter().filter(|spec| spec.command_help) {
            assert!(
                command_spec(spec.name).is_some_and(|found| found.command_help),
                "`{}` must be accepted by the known-command help gate",
                spec.name
            );
        }
        assert!(!command_spec("missing-c1-command").is_some_and(|spec| spec.command_help));
    }

    #[test]
    fn default_help_lists_only_default_help_specs() -> crate::TestResult {
        let top_help = command_help(None);
        let visible = visible_help_commands(&top_help);
        for command in &visible {
            let spec = command_spec(command).ok_or("visible command must have a spec")?;
            assert!(
                spec.default_help,
                "`{command}` appears in default help without default_help=true"
            );
        }
        let expected: Vec<&str> = COMMAND_SPECS
            .iter()
            .filter(|spec| spec.default_help)
            .map(|spec| spec.name)
            .collect();
        assert_eq!(
            expected.len(),
            27,
            "the default catalog excludes retired recovery verbs and hidden compatibility spellings"
        );
        for spec_name in &expected {
            assert!(
                visible.iter().any(|command| command == spec_name),
                "`{spec_name}` has default_help=true but is missing from top-level help"
            );
        }
        let mut actual = visible.clone();
        actual.sort();
        let mut expected_sorted: Vec<String> =
            expected.iter().map(|name| (*name).to_string()).collect();
        expected_sorted.sort();
        assert_eq!(
            actual, expected_sorted,
            "default help must match the exact public spec set, not a slack threshold; got {visible:?}"
        );
        assert!(
            top_help.contains("copilot"),
            "top-level leader passthrough help must list copilot"
        );
        Ok(())
    }

    #[test]
    fn hidden_commands_not_in_default_help() {
        let top_help = command_help(None);
        let visible = visible_help_commands(&top_help);
        assert!(visible.iter().any(|command| command == "doctor"));
        assert!(visible.iter().any(|command| command == "leaders"));
        for command in [
            "results",
            "wait",
            "attach-app-server-leader",
            "identity",
            "watch",
            "sessions",
            "validate",
            "preflight",
            "wait-ready",
            "e2e",
            "peek",
            "coordinator",
        ] {
            assert!(
                !visible.iter().any(|visible| visible == command),
                "`{command}` must stay hidden from default help"
            );
        }
    }

    #[test]
    fn retired_commands_have_no_catalog_machine_or_help_gate() {
        for command in [
            "e2e",
            "allow-peer-talk",
            "results",
            "validate",
            "identity",
            "sessions",
            "watch",
            "peek",
            "wait-ready",
            "preflight",
        ] {
            assert!(
                command_spec(command).is_none(),
                "retired catalog entry: {command}"
            );
            assert!(
                MachineCommand::parse(command).is_none(),
                "retired Machine route: {command}"
            );
            assert!(
                command_help(Some(command)) == HUMAN_NAVIGATION,
                "retired help gate: {command}"
            );
        }
    }

    #[test]
    fn leaders_help_publishes_selectors_and_prune() {
        let help = command_help(Some("leaders"));
        assert!(help.contains("--all"));
        assert!(help.contains("--stale"));
        assert!(help.contains("--search TEXT"));
        assert!(help.contains("--prune"));
        assert!(help.contains("--dry-run"));
    }

    #[test]
    fn observation_a_commands_have_terminal_tiers() {
        for (command, tier) in [
            ("approvals", CommandTier::Core),
            ("profile", CommandTier::Core),
            ("install-skill", CommandTier::Core),
        ] {
            assert_eq!(command_spec(command).map(|spec| spec.tier), Some(tier));
        }
    }

    #[test]
    fn suggestion_index_excludes_hidden_commands() {
        assert_eq!(nearest_subcommand("statu"), Some("status"));
        assert_eq!(nearest_subcommand("leader"), Some("leaders"));
        assert_eq!(nearest_subcommand("fallback-send-leade"), None);
        assert_eq!(nearest_subcommand("coordinato"), None);
    }

    #[test]
    fn copilot_is_listed_as_leader_passthrough_candidate() {
        assert!(command_help(None).contains("copilot"));
        assert_eq!(nearest_subcommand("copliot"), Some("copilot"));
    }

    #[test]
    fn copilot_help_dispatches_as_leader_passthrough() {
        let cwd = tmp_workspace();
        assert_eq!(run(&cli_argv(&["copilot", "--help"]), &cwd), ExitCode::Ok);
    }

    #[test]
    fn t0_help_catalog_lists_command_flags() {
        for (command, flags) in [
            ("send", &["--workspace", "--team", "--json"][..]),
            ("schedule", &["--in", "--every", "--text", "--workspace", "--team", "--json"][..]),
            (
                "status",
                &["--workspace", "--team", "--summary", "--json", "--detail"][..],
            ),
            (
                "restart",
                &[
                    "--team",
                    "--allow-fresh",
                    "--session-converge-deadline",
                    "--json",
                ][..],
            ),
            (
                "reset-agent",
                &["--workspace", "--team", "--discard-session", "--json"][..],
            ),
            (
                "fork-agent",
                &["--as", "--label", "--workspace", "--team", "--json"][..],
            ),
            (
                "remove-agent",
                &[
                    "--workspace",
                    "--team",
                    "--from-spec",
                    "--confirm",
                    "--force",
                    "--json",
                ][..],
            ),
            (
                "doctor",
                &[
                    "--workspace",
                    "--team",
                    "--gate",
                    "--fix-schema",
                    "--cleanup-orphans",
                    "--json",
                ][..],
            ),
            ("stop-agent", &["--workspace", "--team", "--json"][..]),
            ("approvals", &["--workspace", "--team", "--json"][..]),
            (
                "inbox",
                &["--workspace", "--team", "-n", "--limit", "--json"][..],
            ),
        ] {
            let help = command_help(Some(command));
            for flag in flags {
                assert!(
                    help.contains(flag),
                    "`team-agent {command} --help` is missing {flag}"
                );
            }
        }
        let cwd = tmp_workspace();
        for command in ["wait", "attach-app-server-leader", "coordinator"] {
            assert_eq!(
                run(&cli_argv(&[command, "--help"]), &cwd),
                ExitCode::Usage,
                "Machine help must be generic Usage2, not a private flag tutorial"
            );
        }
        std::fs::remove_dir_all(cwd).unwrap();
        assert_eq!(command_help(Some("quick-start")), HUMAN_NAVIGATION);
    }

    #[test]
    fn public_help_templates_and_cli_guidance_are_english() {
        fn assert_english(text: &str) {
            assert!(
                !text.chars().any(|ch| matches!(ch, '\u{3400}'..='\u{9fff}')),
                "unauthorized CJK CLI guidance: {text}"
            );
        }
        assert_english(&default_help());
        assert_eq!(TEAM_TEMPLATE.lines().nth(1), Some("name: current"));
        for spec in COMMAND_SPECS {
            assert_english(spec.summary);
            assert_english(&command_help(Some(spec.name)));
        }
        for text in [
            TEAM_TEMPLATE,
            WORKER_TEMPLATE,
            HUMAN_NAVIGATION,
            crate::cli::route::HELP,
            crate::cli::COMMS_BOUNDARY_TEXT,
            crate::cli::START_TASK_NOTE,
            crate::cli::STATUS_REMINDER,
        ] {
            assert_english(text);
        }
        for command in ["quick-start", "restart", "send"] {
            let payload = CliError::Runtime("fixture failure".to_string())
                .to_payload(Path::new("/tmp/fixture.log"), command);
            assert_english(&payload.action);
        }
    }

    #[test]
    fn start_aliases_share_canonical_help_without_a_force_recreate_surface() {
        let canonical = command_help(Some("start"));
        for alias in ["add-agent", "start-agent"] {
            assert_eq!(command_help(Some(alias)), canonical, "{alias}");
        }
        assert!(command_spec("quick-start").is_none());
        assert!(canonical.contains("--session preserve|auto|fresh"));
        assert!(canonical.contains("--role-file"));
        assert!(!canonical.contains("--force"));
    }

    #[test]
    fn status_help_describes_brief_projection_and_unknown_boundary() {
        let help = command_help(Some("status"));
        for marker in [
            "name/provider/model/effort/runtime_status/activity/health/session_name/tmux_command",
            "Use --json for structured output",
            "unknown means insufficient evidence",
            "tmux_command",
            "contract_seats",
        ] {
            assert!(
                help.contains(marker),
                "status help missing {marker}: {help}"
            );
        }
        assert!(!help.contains("error breakdown via status --summary"));
    }

    #[test]
    fn models_defaults_provider_and_accepts_one_query_form() {
        let defaulted = models_args(&cli_argv(&["gpt", "5.6", "luna"])).unwrap();
        assert_eq!(defaulted.provider, "pi");
        assert_eq!(defaulted.search.as_deref(), Some("gpt 5.6 luna"));

        let cursor = models_args(&cli_argv(&[
            "--provider",
            "cursor",
            "--search",
            "GPT Luna",
        ]))
        .unwrap();
        assert_eq!(cursor.provider, "cursor");
        assert_eq!(cursor.search.as_deref(), Some("GPT Luna"));

        let both = models_args(&cli_argv(&["luna", "--search", "gpt"])).unwrap_err();
        assert!(
            matches!(both, CliError::Usage(message) if message.contains("either QUERY or --search TEXT"))
        );
        let blank = models_args(&cli_argv(&["--search", "   "])).unwrap();
        assert_eq!(blank.search, None);
    }

    #[test]
    #[serial_test::serial(env)]
    fn send_pane_positionals_are_message_not_target() {
        let _env = crate::hermetic::HermeticTestEnv::enter("send-args");
        let cwd = tmp_workspace();
        let args = send_args(&cli_argv(&["--pane", "%1596", "hello"]), &cwd).unwrap();
        assert_eq!(args.pane.as_deref(), Some("%1596"));
        assert_eq!(args.target, None);
        assert_eq!(args.targets, None);
        assert_eq!(args.message, vec!["hello".to_string()]);

        let args = send_args(
            &cli_argv(&["--pane", "%1596", "multi", "word", "message"]),
            &cwd,
        )
        .unwrap();
        assert_eq!(args.target, None);
        assert_eq!(
            args.message,
            vec![
                "multi".to_string(),
                "word".to_string(),
                "message".to_string()
            ]
        );

        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[test]
    #[serial_test::serial(env)]
    fn send_mailbox_and_legacy_progress_map_to_the_one_bit_request() {
        let _env = crate::hermetic::HermeticTestEnv::enter("send-args");
        let cwd = tmp_workspace();
        let mailbox = send_args(&cli_argv(&["leader", "progress", "--mailbox"]), &cwd).unwrap();
        assert_eq!(
            mailbox.presentation.sink,
            crate::messaging::presentation::PresentationSink::Casefile
        );

        let args = send_args(
            &cli_argv(&[
                "leader",
                "progress",
                "--presentation-sink",
                "casefile",
                "--message-class",
                "progress",
                "--case-id",
                "case-9",
            ]),
            &cwd,
        )
        .unwrap();
        assert_eq!(
            args.presentation.sink,
            crate::messaging::presentation::PresentationSink::Casefile
        );
        assert_eq!(
            args.presentation.class,
            crate::messaging::presentation::PresentationClass::Message
        );
        assert_eq!(args.presentation.case_id, None);
    }

    #[test]
    #[serial_test::serial(env)]
    fn send_presentation_flags_fail_closed_when_incomplete() {
        let _env = crate::hermetic::HermeticTestEnv::enter("send-args");
        let cwd = tmp_workspace();
        let error = send_args(
            &cli_argv(&["leader", "progress", "--presentation-sink", "casefile"]),
            &cwd,
        )
        .unwrap_err();
        assert!(matches!(
            error,
            CliError::Usage(message) if message == "invalid send routing: missing_class"
        ));
    }

    #[test]
    #[serial_test::serial(env)]
    fn send_to_name_positionals_are_message_not_target() {
        let _env = crate::hermetic::HermeticTestEnv::enter("send-args");
        let cwd = tmp_workspace();
        let args = send_args(&cli_argv(&["--to-name", "team-a/qa", "hello"]), &cwd).unwrap();
        assert_eq!(args.to_name.as_deref(), Some("team-a/qa"));
        assert_eq!(args.target, None);
        assert_eq!(args.targets, None);
        assert_eq!(args.message, vec!["hello".to_string()]);

        let args = send_args(
            &cli_argv(&["--to-name=team-a/qa", "multi", "word", "message"]),
            &cwd,
        )
        .unwrap();
        assert_eq!(args.target, None);
        assert_eq!(
            args.message,
            vec![
                "multi".to_string(),
                "word".to_string(),
                "message".to_string()
            ]
        );

        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[test]
    #[serial_test::serial(env)]
    fn send_pane_still_rejects_to_and_empty_message() {
        let _env = crate::hermetic::HermeticTestEnv::enter("send-args");
        let cwd = tmp_workspace();
        let err = send_args(
            &cli_argv(&["--pane", "%1596", "--to", "worker", "hello"]),
            &cwd,
        ).unwrap_err();
        assert!(matches!(err, CliError::Usage(ref message) if message.contains("one recipient addressing mode")));
        // The public parser now refuses first; the typed handler must still
        // reject the same conflict if a non-CLI caller constructs it directly.
        let mut args = send_args(&cli_argv(&["--pane", "%1596", "hello"]), &cwd).unwrap();
        args.targets = Some("worker".to_string());
        let err = cmd_send(&args).unwrap_err();
        assert!(
            matches!(err, CliError::Usage(ref message) if message.contains("--pane") && message.contains("--to") && message.contains("cannot") && message.contains("combined")),
            "expected --pane/--to mutual-exclusion usage error, got {err:?}"
        );

        let args = send_args(&cli_argv(&["--pane", "%1596"]), &cwd).unwrap();
        let err = cmd_send(&args).unwrap_err();
        assert!(
            matches!(err, CliError::Usage(ref message) if message.contains("--pane") && message.contains("cannot send an empty message")),
            "expected empty-message usage error, got {err:?}"
        );

        let _ = std::fs::remove_dir_all(&cwd);
    }


    #[test]
    fn source_team_directory_is_its_own_workspace() {
        let cwd = tmp_workspace();
        let ws = tmp_workspace();
        std::fs::write(ws.join("TEAM.md"), "# team\n").unwrap();
        assert_eq!(intent_source_workspace(&ws, &cwd).unwrap(), ws);
        std::fs::remove_dir_all(cwd).unwrap();
        std::fs::remove_dir_all(ws).unwrap();
    }

    #[test]
    fn source_under_dot_team_uses_project_workspace() {
        let cwd = tmp_workspace();
        let team_dir = cwd.join(".team/current");
        std::fs::create_dir_all(&team_dir).unwrap();
        std::fs::write(team_dir.join("TEAM.md"), "# team\n").unwrap();
        assert_eq!(intent_source_workspace(Path::new(".team/current"), &cwd).unwrap(), cwd);
        std::fs::remove_dir_all(cwd).unwrap();
    }

    // ── E8 (N38): 未知子命令 → 最近似建议(additive,不破坏 golden invalid-choice 行) ──
    #[test]
    fn e8_unknown_subcommand_suggests_nearest_known_command() {
        // Compatibility misspellings point to the unified start surface.
        assert_eq!(nearest_subcommand("statu"), Some("status"));
        assert_eq!(nearest_subcommand("add-agen"), Some("start"));
        // Presentation migration: the new canonical short verb is now a
        // prefix candidate in the unchanged shared similarity ranking.
        assert_eq!(nearest_subcommand("start-agnet"), Some("start"));
    }

    #[test]
    fn e8_unknown_subcommand_no_suggestion_when_far() {
        // 完全无关的串不应误配出任何建议。
        assert_eq!(nearest_subcommand("zzzzzzzzzz"), None);
        assert_eq!(nearest_subcommand("x"), None);
    }

    #[test]
    fn e8_levenshtein_basic() {
        // 0.5.45 naming-addressing: distance function moved to
        // `crate::model::name_similarity` (shared with --to-name typo
        // suggestions). Same math, single source.
        use crate::model::name_similarity::levenshtein;
        assert_eq!(levenshtein("kitten", "sitting"), 3);
        assert_eq!(levenshtein("status", "status"), 0);
        assert_eq!(levenshtein("statu", "status"), 1);
    }

    // ─── Stage 4: multi-team ambiguity refusal for destructive commands ───

    fn seed_two_alive_teams_in(ws: &std::path::Path) {
        crate::state::persist::save_runtime_state(
            ws,
            &serde_json::json!({
                "teams": {
                    "alpha": {"status": "alive"},
                    "beta": {"status": "alive"},
                },
            }),
        )
        .unwrap();
    }

    #[test]
    fn refuse_helper_passes_on_single_alive_team() {
        let ws = tmp_workspace();
        crate::state::persist::save_runtime_state(
            &ws,
            &serde_json::json!({"teams": {"alpha": {"status": "alive"}}}),
        )
        .unwrap();
        assert!(
            refuse_if_multi_alive_team_missing_scope("stuck-cancel", &ws, None).is_ok(),
            "single-alive-team workspace must not trigger the ambiguity refusal"
        );
    }

    #[test]
    fn restart_args_builder_refuses_on_multi_alive_team() -> crate::TestResult {
        let ws = tmp_workspace();
        seed_two_alive_teams_in(&ws);
        let argv = cli_argv(&[&ws.to_string_lossy()]);
        // Finish legacy key migration before checking for restart side effects.
        crate::state::persist::load_runtime_state(&ws)?;
        let state = crate::state::persist::runtime_state_path(&ws);
        let before = std::fs::read(&state)?;
        // Only the command can disambiguate a verified leader's teams.
        let err = cmd_restart(&restart_args(&argv, &ws)?)
            .err()
            .ok_or("must refuse")?
            .to_string();
        for expected in ["multiple alive teams", "alpha", "beta", "--team"] {
            assert!(err.contains(expected), "missing {expected}: {err}");
        }
        assert_eq!(std::fs::read(state)?, before);
        std::fs::remove_dir_all(ws)?;
        Ok(())
    }

    #[test]
    fn reset_agent_complete_input_refuses_multi_alive_team_before_agent_validation() -> crate::TestResult {
        let ws = tmp_workspace();
        seed_two_alive_teams_in(&ws);
        let argv = cli_argv(&[
            "nonexistent-agent",
            "--discard-session",
            "--workspace",
            &ws.to_string_lossy(),
        ]);
        let err = reset_agent_args(&argv, &ws).err().ok_or("must refuse")?;
        assert!(
            err.to_string().contains("multiple alive teams"),
            "reset-agent args builder must surface the refusal; got: {err}"
        );
        Ok(())
    }

    #[test]
    fn remove_agent_complete_input_refuses_multi_alive_team_before_agent_validation() -> crate::TestResult {
        let ws = tmp_workspace();
        seed_two_alive_teams_in(&ws);
        let argv = cli_argv(&["nonexistent-agent", "--workspace", &ws.to_string_lossy()]);
        let err = remove_agent_args(&argv, &ws).err().ok_or("must refuse")?;
        assert!(
            err.to_string().contains("multiple alive teams"),
            "remove-agent args builder must surface the refusal; got: {err}"
        );
        Ok(())
    }

    // ──────────── Stage QR: quick-start/restart separation ────────────
    // Design doc: .team/artifacts/quickstart-restart-separation-design.md


}

#[cfg(test)]
#[path = "tests/parser_safety.rs"]
mod parser_safety_tests;
