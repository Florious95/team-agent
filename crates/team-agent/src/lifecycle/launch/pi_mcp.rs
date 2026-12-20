//! ---
//! purpose: Pi executable/catalog 验证、原生/公共 MCP 能力注册与共享启动计划物化
//! contract:
//!   provides:
//!     - name: materialize_pi_plan
//!       what: 为 leader 与 TeamMate 生成同一来源的 Pi CommandPlan
//!     - name: write_pi_wrapper
//!       what: 原子写入 0600 per-seat runtime MCP registration extension
//! boundary:
//!   - 不枚举 Pi session；resume 只重验调用方给出的 exact backing
//!   - 不投递消息、不执行 cleanup 或 doctor 判定
//!   - 仅读取 settings.json 的 sessionDir，不读取 credentials
//! maturity: wired
//! ---

use std::collections::BTreeSet;
use std::fs::OpenOptions;
use std::io::Write;
#[cfg(test)]
use std::cell::RefCell;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use sha2::{Digest, Sha256};

use crate::model::enums::{Provider, ProviderEffort};
use crate::provider::adapters::pi::{build_pi_command_argv, PiCommandRequest, PiSessionSelector};
use crate::provider::{CommandPlan, McpConfig, ProviderError, SessionId};

/// The first executable `pi` on PATH, exactly what the worker's bare `pi`
/// runs: a wrapper, npm symlink or plain binary alike. No inner binary is probed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PiExecutableChain {
    pub path_entry: PathBuf,
    pub pi_version: String,
    pub catalog_sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PiSeatPaths {
    pub runtime_root: PathBuf,
    pub wrapper: PathBuf,
    pub sessions: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PiCleanupAction {
    Remove,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PiCleanupPlan {
    pub delete_paths: Vec<PathBuf>,
    pub retain_paths: Vec<PathBuf>,
    pub process_name_scan: Option<String>,
}

/// ---
/// purpose: 给 remove 生成 Pi 席位 exact cleanup 计划
/// returns: 只删 wrapper 并保留 session backing
/// ---
pub(crate) fn pi_cleanup_plan(action: PiCleanupAction, paths: &PiSeatPaths) -> PiCleanupPlan {
    match action {
        PiCleanupAction::Remove => PiCleanupPlan {
            delete_paths: vec![paths.wrapper.clone()],
            retain_paths: vec![paths.sessions.clone()],
            process_name_scan: None,
        },
    }
}

/// ---
/// purpose: 计算一个 Pi 席位唯一的 Team-owned runtime 路径
/// returns: runtime root、wrapper 与 sessions 路径
/// ---
pub(crate) fn pi_runtime_root(workspace: &Path, team_id: &str, agent_id: &str) -> PathBuf {
    workspace.join(".team/runtime/pi").join(team_id).join(agent_id)
}

pub(crate) fn pi_seat_paths(workspace: &Path, team_id: &str, agent_id: &str) -> PiSeatPaths {
    let runtime_root = pi_runtime_root(workspace, team_id, agent_id);
    let workspace = workspace
        .canonicalize()
        .unwrap_or_else(|_| workspace.to_path_buf());
    // Match Pi's getDefaultSessionDir: sessions/--<encoded absolute cwd>--.
    // Identity comes from --session-id, not a private per-seat directory.
    let sessions = if let Some(value) =
        std::env::var_os("PI_CODING_AGENT_SESSION_DIR").filter(|value| !value.is_empty())
    {
        resolve_pi_path(&workspace, Path::new(&value))
    } else {
        let agent_dir = std::env::var_os("PI_CODING_AGENT_DIR")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| std::env::home_dir().unwrap_or_default().join(".pi/agent"));
        let agent_dir = resolve_pi_path(&workspace, &agent_dir);
        // Pi reads sessionDir before project trust. A present project value
        // shadows the global value, including an empty/null value (default).
        let setting = [
            workspace.join(".pi/settings.json"),
            agent_dir.join("settings.json"),
        ]
        .into_iter()
        .find_map(|path| {
            let value: serde_json::Value =
                serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
            value.get("sessionDir").cloned()
        });
        if let Some(path) = setting
            .as_ref()
            .and_then(serde_json::Value::as_str)
            .filter(|path| !path.is_empty())
        {
            resolve_pi_path(&workspace, Path::new(path))
        } else {
            let encoded = workspace.to_string_lossy();
            let encoded = encoded
                .strip_prefix(['/', '\\'])
                .unwrap_or(&encoded)
                .replace(['/', '\\', ':'], "-");
            agent_dir.join("sessions").join(format!("--{encoded}--"))
        }
    };
    PiSeatPaths {
        wrapper: runtime_root.join("team-mcp.ts"),
        sessions,
        runtime_root,
    }
}

fn resolve_pi_path(workspace: &Path, path: &Path) -> PathBuf {
    let home = std::env::home_dir().unwrap_or_default();
    let path = path
        .strip_prefix("~")
        .map(|tail| home.join(tail))
        .unwrap_or_else(|_| path.to_path_buf());
    let path = if path.is_absolute() {
        path
    } else {
        workspace.join(path)
    };
    // Canonicalize existing parents too (e.g. macOS /var), even for new roots.
    if let Ok(canonical) = path.canonicalize() {
        return canonical;
    }
    path.ancestors()
        .skip(1)
        .find_map(|ancestor| {
            let base = ancestor.canonicalize().ok()?;
            Some(base.join(path.strip_prefix(ancestor).ok()?))
        })
        .unwrap_or(path)
}

/// ---
/// purpose: 为 Pi fresh 启动生成框架预分配 UUID
/// returns: 新 SessionId
/// ---
pub(crate) fn new_pi_session_id() -> SessionId {
    SessionId::new(crate::provider::adapter::next_session_token())
}

/// ---
/// purpose: 解析 pi --list-models 未过滤表格为 provider/model exact ids
/// returns: 保序且无重复的 exact ids
/// errors: 非 UTF-8、header/row 异常、重复或空 catalog 时返回 ProviderError
/// ---
pub(crate) fn parse_pi_list_models_table(bytes: &[u8]) -> Result<Vec<String>, ProviderError> {
    crate::provider::model_catalog::parse_pi_catalog(bytes)
        .map(|records| records.into_iter().map(|record| record.id).collect())
        .map_err(|error| ProviderError::Command(error.pi_legacy_message()))
}

/// ---
/// purpose: 在动态 catalog 中只接受一个字节精确的 qualified model
/// returns: exact catalog id
/// errors: 非 qualified、wildcard、缺失或重复时返回 ProviderError
/// ---
pub(crate) fn select_exact_pi_model(
    models: &[String],
    requested: &str,
) -> Result<String, ProviderError> {
    if requested.trim() != requested
        || requested.is_empty()
        || requested.contains('*')
        || !requested
            .split_once('/')
            .is_some_and(|(provider, model)| !provider.is_empty() && !model.is_empty())
    {
        return Err(ProviderError::Command(format!(
            "Pi model must be a qualified exact catalog id: {requested:?}; list available IDs with team-agent models --provider pi"
        )));
    }
    let mut matches = models.iter().filter(|model| model.as_str() == requested);
    let selected = matches.next().ok_or_else(|| {
        ProviderError::Command(format!("Pi model is not in the live catalog: {requested}; list available IDs with team-agent models --provider pi"))
    })?;
    if matches.next().is_some() {
        return Err(ProviderError::Command(format!(
            "Pi model catalog selection is ambiguous: {requested}"
        )));
    }
    Ok(selected.clone())
}


/// ---
/// purpose: 校验 Pi PATH entry 与 live catalog；MCP 能力在实际 Pi context 验证
/// returns: PATH entry 与 catalog receipt 完整时成功
/// errors: 缺路径或 catalog receipt 时返回 ProviderError
/// ---
pub(crate) fn validate_pi_executable_chain(chain: &PiExecutableChain) -> Result<(), ProviderError> {
    if !chain.path_entry.is_absolute()
        || chain.path_entry.file_name().is_none_or(|name| name != "pi")
        || chain.catalog_sha256.len() != 64
        || !chain
            .catalog_sha256
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit())
        || chain.catalog_sha256.bytes().all(|byte| byte == b'0')
    {
        return Err(ProviderError::Command(
            "Pi executable chain does not provide the required public protocol".to_string(),
        ));
    }
    Ok(())
}

pub(crate) struct PiWrapperRequest<'a> {
    pub destination: &'a Path,
    pub candidate_executable: &'a Path,
    pub mcp_config: &'a McpConfig,
    pub include_tools: &'a [&'a str],
}

fn team_server(
    config: &McpConfig,
) -> Result<serde_json::Map<String, serde_json::Value>, ProviderError> {
    let server = config
        .raw
        .get("team_orchestrator")
        .or_else(|| config.raw.pointer("/mcpServers/team_orchestrator"))
        .and_then(serde_json::Value::as_object)
        .cloned()
        .ok_or_else(|| {
            ProviderError::Command("resolved MCP config is missing team_orchestrator".to_string())
        })?;
    Ok(server)
}

fn candidate_from_mcp_config(config: &McpConfig) -> Result<PathBuf, ProviderError> {
    let server = team_server(config)?;
    let command = server
        .get("command")
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| {
            ProviderError::Command("resolved team_orchestrator MCP command is missing".to_string())
        })?;
    if !command.is_absolute() {
        return Err(ProviderError::Command(
            "resolved team_orchestrator MCP command must be absolute".to_string(),
        ));
    }
    Ok(command)
}

fn render_pi_wrapper(request: &PiWrapperRequest<'_>, editor_generation: Option<&str>) -> Result<String, ProviderError> {
    let allowed = request.include_tools.iter().copied().collect::<BTreeSet<_>>();
    if allowed.is_empty()
        || allowed.len() != request.include_tools.len()
        || allowed
            .iter()
            .any(|tool| !["send_message", "report_result", "get_team_status"].contains(tool))
    {
        return Err(ProviderError::Command(
            "Pi MCP tools must be a non-empty subset of the three Team tools".to_string(),
        ));
    }
    let configured_candidate = candidate_from_mcp_config(request.mcp_config)?;
    let expected = std::fs::canonicalize(request.candidate_executable)
        .unwrap_or_else(|_| request.candidate_executable.to_path_buf());
    let configured = std::fs::canonicalize(&configured_candidate).unwrap_or(configured_candidate);
    if configured != expected {
        return Err(ProviderError::Command(format!(
            "Pi wrapper candidate mismatch: expected {} got {}",
            expected.display(),
            configured.display()
        )));
    }
    let mut server = team_server(request.mcp_config)?;
    if let Some(generation) = editor_generation {
        server.insert("editorSubmitGeneration".into(), generation.into());
    }
    server.insert(
        "command".to_string(),
        serde_json::Value::String(expected.to_string_lossy().into_owned()),
    );
    server.insert(
        "includeTools".to_string(),
        serde_json::Value::Array(
            request
                .include_tools
                .iter()
                .map(|tool| serde_json::Value::String((*tool).to_string()))
                .collect(),
        ),
    );
    server.remove("env");
    let definition = serde_json::to_string(&serde_json::Value::Object(server))
        .map_err(|error| ProviderError::Command(format!("serialize Pi MCP server: {error}")))?;
    let receipt_root = request
        .destination
        .parent()
        .filter(|path| path.is_absolute())
        .ok_or_else(|| {
            ProviderError::Command("Pi MCP wrapper requires an absolute seat directory".to_string())
        })?;
    let receipt_root = serde_json::to_string(&receipt_root.to_string_lossy())
        .map_err(|error| ProviderError::Command(format!("serialize Pi MCP seat directory: {error}")))?;
    Ok(format!(
        "const teamMcpDefinition = {definition};\nconst teamMcpReceiptRoot = {receipt_root};\n\n{}",
        include_str!("pi_mcp_extension.js")
    ))
}

/// ---
/// purpose: 静态核对 wrapper 使用原生/公共 MCP 能力模板与指定 candidate
/// returns: 模板完整且 candidate、seat 目录正确时成功
/// errors: 模板、candidate 或 seat 目录不匹配时返回 ProviderError
/// ---
pub(crate) fn validate_pi_wrapper_source(
    source: &str,
    candidate_executable: &Path,
) -> Result<(), ProviderError> {
    let invalid = || {
        ProviderError::Command(
            "Pi wrapper source is not the owned MCP capability template".to_string(),
        )
    };
    let prefix = source
        .strip_suffix(include_str!("pi_mcp_extension.js"))
        .ok_or_else(invalid)?;
    let (definition, root) = prefix
        .strip_prefix("const teamMcpDefinition = ")
        .and_then(|value| value.split_once(";\nconst teamMcpReceiptRoot = "))
        .ok_or_else(invalid)?;
    let definition: serde_json::Value = serde_json::from_str(definition).map_err(|_| invalid())?;
    let command = definition
        .get("command")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(invalid)?;
    let root: String = serde_json::from_str(root.strip_suffix(";\n\n").ok_or_else(invalid)?)
        .map_err(|_| invalid())?;
    let expected = std::fs::canonicalize(candidate_executable)
        .unwrap_or_else(|_| candidate_executable.to_path_buf());
    if Path::new(command) != expected || !Path::new(&root).is_absolute() {
        return Err(invalid());
    }
    Ok(())
}

/// ---
/// purpose: 在 seat root 原子写入 mode 0600 的 runtime MCP registration extension
/// returns: 最终 wrapper 路径
/// errors: identity、序列化、目录、写盘或 rename 失败时返回 ProviderError
/// ---
#[cfg(test)]
pub(crate) fn write_pi_wrapper(request: PiWrapperRequest<'_>) -> Result<PathBuf, ProviderError> {
    write_pi_wrapper_with_publish(request, |from, to| std::fs::rename(from, to))
}

#[cfg(test)]
pub(crate) fn write_pi_wrapper_with_publish(
    request: PiWrapperRequest<'_>,
    publish: impl FnOnce(&Path, &Path) -> std::io::Result<()>,
) -> Result<PathBuf, ProviderError> {
    write_pi_wrapper_for_launch(request, None, publish)
}

fn write_pi_wrapper_for_launch(
    request: PiWrapperRequest<'_>,
    editor_generation: Option<&str>,
    publish: impl FnOnce(&Path, &Path) -> std::io::Result<()>,
) -> Result<PathBuf, ProviderError> {
    let source = render_pi_wrapper(&request, editor_generation)?;
    validate_pi_wrapper_source(&source, request.candidate_executable)?;
    let parent = request.destination.parent().ok_or_else(|| {
        ProviderError::Io("Pi wrapper destination has no parent directory".to_string())
    })?;
    std::fs::create_dir_all(parent).map_err(|error| {
        ProviderError::Io(format!(
            "Pi wrapper atomic write stage=create_parent path={}: {error}",
            parent.display()
        ))
    })?;
    let temp = parent.join(format!(".team-mcp.ts.{}.tmp", std::process::id()));
    let write_result = (|| {
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&temp)
            .map_err(|error| {
                ProviderError::Io(format!(
                    "Pi wrapper atomic write stage=open_temp path={}: {error}",
                    temp.display()
                ))
            })?;
        file.write_all(source.as_bytes()).map_err(|error| {
            ProviderError::Io(format!(
                "Pi wrapper atomic write stage=write_temp path={}: {error}",
                temp.display()
            ))
        })?;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .map_err(|error| {
                ProviderError::Io(format!(
                    "Pi wrapper atomic write stage=chmod_temp_fd path={}: {error}",
                    temp.display()
                ))
            })?;
        file.sync_all().map_err(|error| {
            ProviderError::Io(format!(
                "Pi wrapper atomic write stage=fsync_temp path={}: {error}",
                temp.display()
            ))
        })?;
        publish(&temp, request.destination).map_err(|error| {
            ProviderError::Io(format!(
                "Pi wrapper atomic write stage=rename_publish from={} to={}: {error}",
                temp.display(),
                request.destination.display()
            ))
        })?;
        Ok(request.destination.to_path_buf())
    })();
    if write_result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    write_result
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PiLeaderArgs {
    pub rpc: bool,
    /// Native leader tokens, in order. Append once after the managed argv.
    pub passthrough: Vec<String>,
    pub model: Option<String>,
    pub effort: Option<ProviderEffort>,
    pub session_dir: Option<PathBuf>,
}

/// Parse only the leader flags handled by the materializer. The launcher
/// normally removes its own "--"; do not guess the arity of native flags.
pub(crate) fn parse_pi_leader_args(args: &[String]) -> Result<PiLeaderArgs, ProviderError> {
    let args = args.strip_prefix(&["--".to_string()]).unwrap_or(args);
    let mut model = None;
    let mut effort = None;
    let mut session_dir = None;
    let mut rpc = false;
    let mut passthrough = Vec::new();
    let owned = |token: &str| {
        matches!(
            token.split('=').next(),
            Some("--model" | "--thinking" | "--session-dir" | "--mode" | "--cli-args")
        )
    };
    let mut index = 0;
    while index < args.len() {
        let flag = args[index].as_str();
        if flag == "--" {
            passthrough.extend_from_slice(&args[index..]);
            break;
        }
        if !owned(flag) {
            passthrough.push(args[index].clone());
            index += 1;
            continue;
        }
        if flag.contains('=') || flag == "--cli-args" {
            return Err(ProviderError::Command(format!(
                "invalid Pi leader option at index {index}"
            )));
        }
        let value = args
            .get(index + 1)
            .filter(|value| !value.is_empty() && *value != "--" && !owned(value))
            .ok_or_else(|| {
                ProviderError::Command(format!("Pi leader argument {flag} requires a value"))
            })?;
        match flag {
            "--mode" if !rpc && value == "rpc" => rpc = true,
            "--model" if model.is_none() => model = Some(value.clone()),
            "--session-dir" if session_dir.is_none() => {
                session_dir = Some(PathBuf::from(value));
            }
            "--thinking" if effort.is_none() => {
                let parsed = ProviderEffort::parse(value).ok_or_else(|| {
                    ProviderError::Command(format!("unknown Pi thinking effort {value:?}"))
                })?;
                effort = parsed
                    .resolve_for_provider(Provider::Pi)
                    .map_err(|reason| ProviderError::Command(reason.to_string()))?;
            }
            _ => {
                return Err(ProviderError::Command(format!(
                    "Pi leader accepts one --model, --thinking, --session-dir and --mode rpc; invalid option at index {index}"
                )));
            }
        }
        index += 2;
    }
    if model.as_ref().is_some_and(|model| {
        model.contains('*')
            || !model
                .split_once('/')
                .is_some_and(|(provider, name)| !provider.is_empty() && !name.is_empty())
    }) {
        return Err(ProviderError::Command(
            "Pi leader --model must be a qualified exact id".to_string(),
        ));
    }
    Ok(PiLeaderArgs {
        rpc,
        passthrough,
        model,
        effort,
        session_dir,
    })
}

fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

#[cfg(test)]
#[derive(Debug, Default)]
pub(crate) struct PiCatalogTestObservation {
    pub(crate) spawn_count: usize,
    pub(crate) argv: Vec<String>,
    pub(crate) parent_pid: Option<u32>,
    pub(crate) parent_exit_success: Option<bool>,
    pub(crate) parent_exit_code: Option<i32>,
    pub(crate) reader_timeout: bool,
}

#[cfg(test)]
struct PiCatalogTestContext {
    receipt: PathBuf,
    helper_mode: Option<String>,
    observation: PiCatalogTestObservation,
}

#[cfg(test)]
thread_local! {
    static PI_CATALOG_TEST_CONTEXT: RefCell<Option<PiCatalogTestContext>> = const { RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn with_pi_catalog_test_observation<T>(
    receipt: &Path,
    helper_mode: Option<&str>,
    action: impl FnOnce() -> T,
) -> crate::TestResult<(T, PiCatalogTestObservation)> {
    PI_CATALOG_TEST_CONTEXT.with(|slot| {
        assert!(slot
            .replace(Some(PiCatalogTestContext {
                receipt: receipt.to_path_buf(),
                helper_mode: helper_mode.map(str::to_owned),
                observation: PiCatalogTestObservation::default(),
            }))
            .is_none());
        let result = action();
        let context = slot.take().ok_or("Pi catalog test context")?;
        Ok((result, context.observation))
    })
}

#[cfg(test)]
fn observe_pi_catalog_test(f: impl FnOnce(&mut PiCatalogTestContext)) {
    PI_CATALOG_TEST_CONTEXT.with(|slot| {
        if let Some(context) = slot.borrow_mut().as_mut() {
            f(context);
        }
    });
}


/// Shared bounded native-command runner; launch preflight keeps its exact model gate.
pub(crate) fn run_pi_catalog(
    executable: &Path,
    timeout: Duration,
    max_bytes: u64,
) -> Result<Vec<u8>, String> {
    #[cfg(not(test))]
    let extra_env = Vec::new();
    #[cfg(test)]
    let mut extra_env = Vec::new();
    #[cfg(test)]
    observe_pi_catalog_test(|context| {
        context.observation.spawn_count += 1;
        context.observation.argv.push("--list-models".to_string());
        extra_env.push(("TEAM_AGENT_MODELS_TIMEOUT_RECEIPT".into(), context.receipt.as_os_str().into()));
        if let Some(mode) = context.helper_mode.as_deref() {
            extra_env.push(("TEAM_AGENT_MODELS_TIMEOUT_MODE".into(), mode.into()));
        }
    });
    crate::provider::model_catalog::run_command(
        executable, &["--list-models"], None, None, &[], &extra_env, timeout, max_bytes,
        &mut PiCatalogObserver,
    )
    .map_err(|error| error.pi_legacy_message())
}

struct PiCatalogObserver;
impl crate::provider::model_catalog::CatalogObserver for PiCatalogObserver {
    #[cfg(test)]
    fn spawned(&mut self, pid: u32) {
        observe_pi_catalog_test(|context| context.observation.parent_pid = Some(pid));
    }

    #[cfg(test)]
    fn exited(&mut self, status: &std::process::ExitStatus) {
        observe_pi_catalog_test(|context| {
            context.observation.parent_exit_success = Some(status.success());
            context.observation.parent_exit_code = status.code();
        });
    }

    #[cfg(test)]
    fn output_timeout(&mut self) {
        observe_pi_catalog_test(|context| context.observation.reader_timeout = true);
    }
}

pub(crate) fn pi_model_candidates(requested: &str) -> Result<Vec<String>, ProviderError> {
    let executable = pi_path_entry()?;
    let catalog = run_pi_catalog(&executable, Duration::from_secs(10), 1024 * 1024)
        .map_err(ProviderError::Command)?;
    let models = parse_pi_list_models_table(&catalog)?;
    Ok(models
        .into_iter()
        .filter(|model| {
            model
                .rsplit_once('/')
                .is_some_and(|(_, name)| name == requested)
        })
        .collect())
}

/// The shell's own PATH choice: the first executable `pi`, kept as found.
fn pi_path_entry() -> Result<PathBuf, ProviderError> {
    let path = std::env::var_os("PATH")
        .ok_or_else(|| ProviderError::Command("PATH is not set".to_string()))?;
    team_agent_contract::host::command::PublicCommand::resolve("pi", &path)
        .map(|command| command.entry)
        .map_err(|_| ProviderError::Command("Pi executable not found on PATH".to_string()))
}

fn command_stdout(executable: &Path, args: &[&str]) -> Result<Vec<u8>, ProviderError> {
    let mut command = Command::new(executable);
    crate::layout::worker_env::scrub_command(&mut command);
    let output = command.args(args)
        .output()
        .map_err(|error| {
            ProviderError::Io(format!(
                "{} {}: {error}",
                executable.display(),
                args.join(" ")
            ))
        })?;
    if !output.status.success() {
        return Err(ProviderError::Command(format!(
            "{} {} exited {}",
            executable.display(),
            args.join(" "),
            output.status
        )));
    }
    Ok(output.stdout)
}

/// ---
/// purpose: 从当前 PATH 环境测量 Pi launch/real executable 与 live catalog，不检查 Pi packages
/// returns: 已验证的 chain 与同次 live catalog exact ids
/// errors: 缺失、命令失败或任一公共 protocol capability 缺失时返回 ProviderError
/// ---
pub(crate) fn resolve_pi_executable_chain(
) -> Result<(PiExecutableChain, Vec<String>), ProviderError> {
    // Probe through the PATH entry itself so a user wrapper sees every probe.
    let path_entry = pi_path_entry()?;
    let version =
        String::from_utf8(command_stdout(&path_entry, &["--version"])?).map_err(|error| {
            ProviderError::Command(format!("Pi version output is not UTF-8: {error}"))
        })?;
    let catalog = command_stdout(&path_entry, &["--list-models"])?;
    let models = parse_pi_list_models_table(&catalog)?;
    let chain = PiExecutableChain {
        path_entry,
        pi_version: version.trim().to_string(),
        catalog_sha256: sha256(&catalog),
    };
    validate_pi_executable_chain(&chain)?;
    Ok((chain, models))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PiSessionScope {
    Isolated,
    NativeDefault,
}

/// Zero-argument managed Pi is the interactive leader entry. Only that route
/// may use Pi's cwd-keyed native session root; every explicit or worker route
/// remains Team Agent session-isolated.
pub(crate) fn pi_leader_session_scope(
    provider_args: &[String],
    external_path: bool,
    allow_nested_attach: bool,
) -> PiSessionScope {
    if provider_args.is_empty() && !external_path && !allow_nested_attach {
        PiSessionScope::NativeDefault
    } else {
        PiSessionScope::Isolated
    }
}

pub(crate) struct PiMaterializeRequest<'a> {
    pub workspace: &'a Path,
    pub team_id: &'a str,
    pub agent_id: &'a str,
    pub model: Option<&'a str>,
    pub effort: Option<ProviderEffort>,
    pub system_prompt: &'a str,
    pub team_mcp_tools: &'a [&'a str],
    pub mcp_config: &'a McpConfig,
    pub session_scope: PiSessionScope,
    /// Explicit native --session-dir, or the recorded root for exact resume.
    pub session_dir: Option<&'a Path>,
}

/// ---
/// purpose: 共享物化 Pi leader 与 TeamMate 的 wrapper 和 CommandPlan
/// returns: isolated seats use native --session-id for exact capture in shared native roots;
///          the zero-argument interactive leader preserves Pi's defaults
/// errors: resolver、exact model、wrapper 或 argv 构造失败时返回 ProviderError
/// ---
pub(crate) fn materialize_pi_plan(
    request: PiMaterializeRequest<'_>,
) -> Result<CommandPlan, ProviderError> {
    materialize_pi_plan_with_args(request, &[])
}

pub(crate) fn materialize_pi_plan_with_args(
    request: PiMaterializeRequest<'_>, cli_args: &[String],
) -> Result<CommandPlan, ProviderError> {
    materialize_pi_plan_with_session(request, None, cli_args)
}

/// ---
/// purpose: 用上游已验证的 captured id/path 物化 Pi exact-path resume 计划
/// returns: 与 fresh 共用 resolver/wrapper/argv builder，且不再生成 session id
/// errors: backing 缺失、越出 recorded root 或 header id/cwd 不匹配时拒绝
/// ---
pub(crate) fn materialize_pi_resume_plan(
    request: PiMaterializeRequest<'_>,
    session_id: &SessionId,
    session_path: &Path,
    spawn_cwd: &Path,
) -> Result<CommandPlan, ProviderError> {
    materialize_pi_resume_plan_with_args(request, session_id, session_path, spawn_cwd, &[])
}

pub(crate) fn materialize_pi_resume_plan_with_args(
    request: PiMaterializeRequest<'_>,
    session_id: &SessionId,
    session_path: &Path,
    spawn_cwd: &Path,
    cli_args: &[String],
) -> Result<CommandPlan, ProviderError> {
    materialize_pi_plan_with_session(request, Some((session_id, session_path, spawn_cwd)), cli_args)
}

fn materialize_pi_plan_with_session(
    request: PiMaterializeRequest<'_>,
    resume: Option<(&SessionId, &Path, &Path)>,
    cli_args: &[String],
) -> Result<CommandPlan, ProviderError> {
    let rpc = crate::pi_args::validate(cli_args).map_err(ProviderError::Command)?;
    let route = crate::pi_args::route(cli_args).map_err(ProviderError::Command)?;
    let (_, catalog) = resolve_pi_executable_chain()?;
    let model = request
        .model
        .map(|model| select_exact_pi_model(&catalog, model))
        .transpose()?;
    let mut paths = pi_seat_paths(request.workspace, request.team_id, request.agent_id);
    if let Some(session_dir) = request.session_dir {
        paths.sessions = resolve_pi_path(request.workspace, session_dir);
    } else if resume
        .is_some_and(|(_, path, _)| path.starts_with(paths.runtime_root.join("sessions")))
    {
        // Older state may still point at the original Team-owned backing.
        paths.sessions = paths.runtime_root.join("sessions");
    }
    let session_dir = match request.session_scope {
        PiSessionScope::Isolated => Some(paths.sessions.as_path()),
        PiSessionScope::NativeDefault => None,
    };
    let resume = if let Some((session_id, session_path, spawn_cwd)) = resume {
        let session_dir = session_dir.ok_or_else(|| {
            ProviderError::ResumeUnavailable(format!(
                "Pi session root is unavailable {}",
                paths.sessions.display()
            ))
        })?;
        let session_root = std::fs::canonicalize(session_dir).map_err(|error| {
            ProviderError::ResumeUnavailable(format!(
                "Pi session root is unavailable {}: {error}",
                paths.sessions.display()
            ))
        })?;
        let exact_path = std::fs::canonicalize(session_path).map_err(|error| {
            ProviderError::ResumeUnavailable(format!(
                "Pi exact session backing is unavailable {}: {error}",
                session_path.display()
            ))
        })?;
        if !exact_path.starts_with(&session_root) {
            return Err(ProviderError::ResumeUnavailable(format!(
                "Pi exact session backing is outside the recorded seat root: {}",
                exact_path.display()
            )));
        }
        crate::provider::session_scan::pi::validate_exact_backing(
            &exact_path,
            session_id,
            spawn_cwd,
        )?;
        Some((session_id, exact_path))
    } else {
        if let Some(session_dir) = session_dir {
            if !session_dir.is_absolute() {
                return Err(ProviderError::Io(
                    "Pi sessions require an absolute PI_CODING_AGENT_DIR or user home".to_string(),
                ));
            }
            std::fs::create_dir_all(session_dir).map_err(|error| {
                ProviderError::Io(format!("{}: {error}", session_dir.display()))
            })?;
        }
        None
    };
    let candidate = candidate_from_mcp_config(request.mcp_config)?;
    // A resumed Pi can keep its native session UUID across distinct launches.
    let pi_editor_generation = (!rpc && request.agent_id != "leader").then(crate::provider::adapter::next_session_token);
    let mut config = request.mcp_config.clone();
    if rpc {
        let mut server = team_server(&config)?;
        server.insert("piRpcMode".into(), true.into());
        config.raw = serde_json::json!({"team_orchestrator": server});
    }
    let wrapper = write_pi_wrapper_for_launch(PiWrapperRequest {
        destination: &paths.wrapper,
        candidate_executable: &candidate,
        mcp_config: &config,
        include_tools: request.team_mcp_tools,
    }, pi_editor_generation.as_deref(), |from, to| std::fs::rename(from, to))?;
    let (mut argv, expected_session_id) = if let Some((_session_id, exact_path)) = resume {
        let argv = build_pi_command_argv(PiCommandRequest {
            extension: &wrapper,
            model: model.as_deref(),
            effort: request.effort,
            system_prompt: request.system_prompt,
            session_dir,
            session: PiSessionSelector::Resume { path: &exact_path },
            agent_id: request.agent_id,
        })?;
        (argv, None)
    } else {
        let session_id =
            (request.session_scope == PiSessionScope::Isolated).then(new_pi_session_id);
        let argv = build_pi_command_argv(PiCommandRequest {
            extension: &wrapper,
            model: model.as_deref(),
            effort: request.effort,
            system_prompt: request.system_prompt,
            session_dir,
            session: session_id.as_ref().map_or(PiSessionSelector::Fresh, |id| {
                PiSessionSelector::FreshWithId { id }
            }),
            agent_id: request.agent_id,
        })?;
        (argv, session_id)
    };
    argv.splice(1..1, route);
    argv.extend_from_slice(cli_args);
    Ok(CommandPlan {
        argv,
        expected_session_id,
        provider_projects_root: session_dir.map(Path::to_path_buf),
        managed_mcp_config: false,
        pi_editor_generation,
    })
}
