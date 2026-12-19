//! Controlled Codex 0.160.1 grammar/identity regressions, not native Team G1–G5.
//! Frames follow the tagged openai/codex TUI snapshots (`--no-alt-screen`).
#![cfg(unix)]
mod support;
use std::{collections::BTreeMap, ffi::OsString, os::unix::fs::PermissionsExt, path::{Path, PathBuf}, time::Duration};
use team_agent_contract::contract::{delivery::*, descriptor::*, fork::{resolve_fork, select_new_seat_mode, ForkMode, ForkRequest}, hooks::*, plan::*, probe::*, session::*, types::*};
use team_agent_contract::host::{command::*, digest, process::resolve_cwd};
use team_agent_contract::providers::codex::{catalog::*, interaction::*, launcher::*, *};

const SID: &str = "01a13e52-77d5-7580-81cc-2f5d4749aba1";
const HEADER: &str = "Team Agent message from leader for task-1:";
const TOKEN: &str = "[team-agent-token:message-1]";
const PLACEHOLDER: &str = "Ask Codex to do anything";
const FOOTER: &str = "? for shortcuts                                                          100% context left";
const CATALOG: &str = r#"{"models":[
 {"slug":"gpt-6-luna","display_name":"GPT-6-Luna","visibility":"list","supported_reasoning_levels":[{"effort":"low","description":"l"},{"effort":"medium","description":"m"},{"effort":"high","description":"h"},{"effort":"xhigh","description":"x"},{"effort":"max","description":"M"}]},
 {"slug":"gpt-6-sol","display_name":"GPT-6-Sol","visibility":"list","supported_reasoning_levels":[{"effort":"none","description":"n"},{"effort":"low","description":"l"},{"effort":"ultra","description":"u"}]},
 {"slug":"codex-auto-review","display_name":"Codex Auto Review","visibility":"hide","supported_reasoning_levels":[]}
]}"#;

fn adapter() -> CodexAdapter {
    CodexAdapter::new(McpStdio { executable: "/fake/candidate".into(), arguments: vec!["contract-mcp".into(), "a b/中文".into()],
        environment: BTreeMap::from([("OWNED_VALUE".into(), "quoted \"text\"\nnext".into())]) }).unwrap()
}
fn identity() -> InstanceIdentity {
    InstanceIdentity { scope: ScopeId::new("scope").unwrap(), seat: SeatId::new("worker").unwrap(), instance: InstanceId::new("instance").unwrap(), generation: Generation(1) }
}
fn scope(sequence: u64) -> EvidenceScope {
    EvidenceScope { identity: identity(), endpoint: "/owned/tmux.sock".into(), pane: "%0".into(), binding: "owned".into(),
        session: Some(NativeSessionId::new(SID).unwrap()), sequence, observed_at: Duration::from_millis(sequence * 100),
        valid_for: Duration::from_secs(2), source: "controlled-fixture".into() }
}
/// History above the live bottom pane, then the composer row and footer.
fn screen(history: &str, composer: &str) -> String {
    format!("  >_ OpenAI Codex (v0.160.1)\n     seat\n\n  Shall we turn “huh?” into “aha!”?\n\n{history}\n\n› {composer}\n\n  {FOOTER}\n")
}
fn status(cwd: &str, id: &str) -> String {
    format!("› /status\n\n  >_ OpenAI Codex (v0.160.1)\n\n  Visit https://chatgpt.com/codex/settings/usage for up-to-date\n  information on rate limits and credits\n\n  Model:           gpt-6-luna (reasoning medium)\n  Directory:       {cwd}\n  Permissions:     Full Access\n  Agents.md:       <none>\n  Session:         {id}\n\n  Context window:  100% left (0 used / 272K)\n  Limits:          refreshing")
}
fn shape(text: &str) -> InputShape {
    InputShape { sha256: digest(text.as_bytes()), bytes: text.len(), lines: text.lines().count(), first_line: text.lines().next().unwrap().into() }
}
fn frame(text: String, operation: Operation, step: Option<StepKind>, latch: PasteLatch) -> CaptureFrame {
    let payload = format!("{HEADER}\n\nCompute 123 * 45.\n\n{TOKEN}");
    CaptureFrame { scope: scope(2), text, cwd: Some("/owned/cwd".into()), input: Some(shape(&payload)),
        baseline: Some(CaptureBaseline { scope: scope(1), text: screen("", PLACEHOLDER) }), profile_id: PROFILE.into(), operation,
        message: matches!(operation, Operation::FirstBusiness | Operation::OrdinarySend).then(|| MessageId::new("message-1").unwrap()),
        attempt: Some(AttemptId::new("attempt-1").unwrap()), after_step: step, paste_latch: latch }
}
fn evidence(text: String, version: &str) -> ScopedSessionEvidence {
    ScopedSessionEvidence { scope: scope(1), provider: ProviderId::new(ID).unwrap(),
        native: NativeIdentity { version: version.into(), harness: "codex".into(), ui: "tui".into(), platform: Platform::MacOs, executable_sha256: digest(b"native") },
        cwd: CwdIdentity { path: "/owned/cwd".into(), identity: digest(b"cwd") }, origin: CaptureOrigin::CurrentNativeSession,
        evidence_kind: EvidenceKind::Fixture, evidence_sha256: digest(text.as_bytes()), record: text.into_bytes() }
}

#[test]
fn all_facets_and_hooks_disclose_owned_argv_server_coexistence_under_a_distinct_key() {
    let a = adapter(); let hooks = a.hooks();
    assert_eq!(CODEX_DESCRIPTOR.identity.id, "codex_tui");
    assert_eq!(CODEX_DESCRIPTOR.identity.binary, "codex");
    assert!(CODEX_DESCRIPTOR.identity.aliases.is_empty(), "the shared legacy key is a declaration, never an alias");
    for operation in [Operation::Catalog, Operation::Fresh, Operation::Resume, Operation::FirstBusiness, Operation::SessionInspect, Operation::Stop] {
        validate_descriptor(&CODEX_DESCRIPTOR, &hooks, operation).unwrap();
    }
    // A distinct new seat forks through the provider's own CLI; snapshot and
    // in-window branches stay closed.
    validate_descriptor(&CODEX_DESCRIPTOR, &hooks, Operation::NativeNewSeat).unwrap();
    assert_eq!(select_new_seat_mode(&CODEX_DESCRIPTOR).unwrap(), ForkMode::NativeNewSeat);
    for operation in [Operation::NewSeatFullSnapshot, Operation::InWindowBranch] {
        assert!(validate_descriptor(&CODEX_DESCRIPTOR, &hooks, operation).is_err(), "{operation:?}");
    }
    assert_eq!(CODEX_DESCRIPTOR.mcp.carrier, Support::Supported(McpCarrier::Argv));
    assert_eq!(CODEX_DESCRIPTOR.mcp.isolation, McpIsolation::OwnedServerIsolated);
    assert_eq!(CODEX_DESCRIPTOR.mcp.scope, ResourceScope::RuntimeRoot);
    assert_eq!(CODEX_DESCRIPTOR.workspace.config_scope, ResourceScope::RuntimeRoot);
    assert!(CODEX_DESCRIPTOR.workspace.shared_cwd);
    assert_eq!(CODEX_DESCRIPTOR.tool_names.naming, Support::Supported(ToolNaming::RuntimeBound));
    assert_eq!(CODEX_DESCRIPTOR.prompt.carrier, Support::Supported(PromptCarrier::Argv));
    assert_eq!(CODEX_DESCRIPTOR.session.fresh, FreshSession::CaptureAfterLaunch);
    assert_eq!(CODEX_DESCRIPTOR.session.resume, Support::Supported(ResumeMode::ExactId));
    assert_eq!(CODEX_DESCRIPTOR.effort.carrier, Support::Supported(ValueCarrier::ConfigArgument { flag: "-c", key: "model_reasoning_effort" }));
    assert!(CODEX_DESCRIPTOR.effort.model_dependent && !CODEX_DESCRIPTOR.effort.inherit_team_default);
    assert!(CODEX_DESCRIPTOR.effort.admission.iter().all(|admission| *admission == EffortAdmission::Pass));
    assert!(matches!(CODEX_DESCRIPTOR.startup.authorized_consent, Support::Unsupported(_)));
    let bypass = CODEX_DESCRIPTOR.bypass.intent.require("bypass").unwrap();
    assert_eq!(bypass.enabled_arguments, ["--dangerously-bypass-approvals-and-sandbox"]);
    assert!(!bypass.requires_startup_consent);
    assert_eq!(POLICY, digest(POLICY_RECIPE.as_bytes()));
    assert_eq!(CONTROLS.iter().map(|control| control.command).collect::<Vec<_>>(), ["/exit"]);
    PROFILES[0].policy.require("policy").unwrap().validate().unwrap();
    assert_eq!(PROFILES[0].policy.require("policy").unwrap().max_submit_keys, 1);
}
#[test]
fn evergreen_version_keeps_prerelease_and_bounds_bad_input() {
    for version in ["0.160.1", "0.162.1", "1.0.0-alpha.3", "12.345.6789"] {
        assert_eq!(parse_version(format!("codex-cli {version}\n").as_bytes()).unwrap(), version);
    }
    for bad in ["0.160.1", "codex 0.160.1", "codex-cli 0.160", "codex-cli 01.160.1", "codex-cli 0.160.1-", "codex-cli 0.160.1-a_b", "codex-cli 0.160.1\nextra"] {
        assert!(parse_version(bad.as_bytes()).is_err(), "{bad}");
    }
    let error = parse_version(&[b'x'; 900]).unwrap_err().to_string();
    assert!(error.contains("truncated=true")); assert!(error.len() < 450);
}
#[test]
fn catalog_keeps_listed_ids_and_their_own_team_efforts_without_fallback() {
    let records = parse_catalog(CATALOG.as_bytes()).unwrap();
    assert_eq!(records.iter().map(|record| record.id.as_str()).collect::<Vec<_>>(), ["gpt-6-luna", "gpt-6-sol"]);
    assert_eq!(records[0].efforts, Support::Supported(vec![Effort::Low, Effort::Medium, Effort::High, Effort::Xhigh, Effort::Max]));
    assert_eq!(records[1].efforts, Support::Supported(vec![Effort::Low, Effort::Ultra]), "none is not a Team tier");
    assert!(matches!(parse_catalog(CATALOG.replace("gpt-6-sol", "gpt-6-luna").as_bytes()), Err(ContractError::AmbiguousModel)));
    for slug in ["group/grok4.7", "cursor/grok-4.7@500k", "grok/grok-4.7@500k", "vendor/model:tag"] {
        assert_eq!(parse_catalog(CATALOG.replace("gpt-6-luna", slug).as_bytes()).unwrap()[0].id, slug, "namespaced/tagged slug");
    }
    for bad in [CATALOG.replace("\"hide\"", "\"secret\""), CATALOG.replace("supported_reasoning_levels\":[]", "supported_reasoning_levels\":null"),
        CATALOG.replace("\"list\"", "\"hide\""), "{\"models\":[]}".into(), "not json".into(), CATALOG.replace("gpt-6-luna", "gpt 6 luna"),
        CATALOG.replace("{\"effort\":\"high\",\"description\":\"h\"}", "{\"effort\":\"low\",\"description\":\"h\"}")]
    {
        assert!(parse_catalog(bad.as_bytes()).is_err(), "{bad}");
    }
}
#[test]
fn owned_server_overrides_are_toml_values_with_the_fixed_server_name() {
    let owner = identity();
    let key = server_key(&owner);
    let values: Vec<String> = adapter().mcp_overrides(&owner).unwrap().into_iter().map(|value| value.into_string().unwrap()).collect();
    assert!(values.chunks(2).all(|pair| pair[0] == "-c"));
    let values: Vec<&str> = values.iter().skip(1).step_by(2).map(String::as_str).collect();
    assert_eq!(values, [
        "mcp_servers.team_orchestrator.command=\"/fake/candidate\"",
        "mcp_servers.team_orchestrator.args=[\"contract-mcp\", \"a b/中文\"]",
        "mcp_servers.team_orchestrator.env={ \"OWNED_VALUE\" = \"quoted \\\"text\\\"\\nnext\" }",
        "mcp_servers.team_orchestrator.tool_timeout_sec=600.0",
        "mcp_servers.team_orchestrator.default_tools_approval_mode=\"approve\"",
        "mcp_servers.team_orchestrator.omit_tools_from=[\"deferred\"]",
    ]);
    let mut other = owner.clone(); other.generation = Generation(2); assert_ne!(key, server_key(&other));
    other = owner; other.seat = SeatId::new("peer").unwrap(); assert_ne!(key, server_key(&other));
    assert!(CodexAdapter::new(McpStdio { executable: "/fake/candidate".into(), arguments: vec!["bell\u{7}".into()], environment: BTreeMap::new() })
        .unwrap().mcp_overrides(&identity()).is_err());
}

struct Runner;
impl CommandRunner for Runner {
    fn run(&mut self, request: &CommandRequest) -> CommandReceipt {
        // Probes run the PATH entry itself and leave the user's environment alone.
        assert_eq!(request.arguments, [OsString::from("--version")]);
        assert_eq!(request.executable.file_name().unwrap(), "codex");
        assert!(request.environment.set.is_empty() && request.environment.remove.is_empty());
        CommandReceipt { end: CommandEnd::Exited, exit_code: Some(0), child_pid: Some(42), child_reaped: true,
            stdout: b"codex-cli 0.160.1\n".to_vec(), stderr: vec![], elapsed: Duration::from_millis(1) }
    }
}
fn write_executable(path: &Path, bytes: &[u8]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}
/// vendor/bin/codex -> vendor/lib/codex.js (`#!/usr/bin/env node`) and a
/// `node` on the same PATH, the layout an npm install leaves. `node` resolves
/// to `image` (a real native program, so exec-through is observable).
fn npm_install(root: &Path, image: &Path) -> (PathBuf, PathBuf) {
    let (bin, script, runtime) = (root.join("vendor/bin"), root.join("vendor/lib/codex.js"), root.join("runtime/bin"));
    write_executable(&script, b"#!/usr/bin/env node\n// Unified entry point for the Codex CLI.\n");
    std::fs::create_dir_all(&bin).unwrap();
    std::os::unix::fs::symlink(&script, bin.join("codex")).unwrap();
    std::fs::create_dir_all(&runtime).unwrap();
    std::os::unix::fs::symlink(image, runtime.join("node")).unwrap();
    (bin, runtime)
}
fn codex_launch(sandbox: &support::Sandbox, command: &PublicCommand, project: &Path) -> (CodexAdapter, LaunchRequest, CatalogObservation, RuntimeInstallation) {
    let bounds = ReadBounds { deadline: Duration::from_secs(10), max_output_bytes: 65536 };
    let metadata = probe_launcher(command, &mut Runner, bounds).unwrap();
    let mut runtime = probe_runtime(command, &sandbox.parent, &mut Runner, bounds).unwrap(); runtime.native.platform = Platform::MacOs;
    let catalog = CatalogObservation { provider: ProviderId::new(ID).unwrap(), native: metadata, schema: CATALOG_SOURCE.schema.into(), models: parse_catalog(CATALOG.as_bytes()).unwrap() };
    let catalog = runtime.bind_catalog(&catalog).unwrap();
    let a = adapter().with_runtime(runtime.clone());
    std::fs::create_dir_all(&sandbox.root).unwrap();
    std::fs::create_dir_all(project).unwrap();
    let mut r = support::request(&sandbox.root, "worker"); r.provider = ID.into(); r.native = runtime.native.clone();
    r.paths.cwd = resolve_cwd(project).unwrap();
    r.paths.launcher = runtime.launcher(); r.paths.executable = runtime.engine.clone(); r.paths.candidate = "/fake/candidate".into();
    r.model = Some("gpt-6-luna".into()); r.prompt = Some("user\nproject\nrole\nTEAM".into()); r.input_profile = Some(PROFILE.into()); r.bypass = true;
    (a, r, catalog, runtime)
}
fn plan(a: &CodexAdapter, r: &LaunchRequest, catalog: &CatalogObservation) -> Result<(ResolvedLaunch, LaunchPlan), ContractError> {
    let resolved = resolve_launch(&CODEX_DESCRIPTOR, &a.hooks(), r, Some(catalog))?;
    let plan = a.plan(&resolved)?; validate_launch_plan(&CODEX_DESCRIPTOR, &resolved, &plan)?;
    Ok((resolved, plan))
}
fn strings(plan: &LaunchPlan) -> Vec<String> { plan.arguments.iter().map(|arg| arg.to_str().unwrap().to_owned()).collect() }

#[test]
fn engine_is_derived_from_the_path_route_never_a_guessed_install() {
    let sandbox = support::Sandbox::new();
    let echo = Path::new("/bin/echo").canonicalize().unwrap();
    // npm: the route ends in an `env node` launcher; PATH's own node is the image.
    let (bin, runtime) = npm_install(&sandbox.parent, Path::new("/bin/echo"));
    let wrappers = sandbox.parent.join("user wrappers");
    write_executable(&wrappers.join("codex"), format!("#!/bin/sh\nexec '{}' \"$@\"\n", bin.join("codex").display()).as_bytes());
    let path = std::env::join_paths([wrappers.as_path(), bin.as_path(), runtime.as_path()]).unwrap();
    let command = PublicCommand::resolve("codex", &path).unwrap();
    assert_eq!(command.entry, wrappers.join("codex"), "the user wrapper is the public entry");
    assert_eq!(resolve_engine(&command).unwrap(), echo);
    // Standalone: the first non-script image on the route.
    let standalone = sandbox.parent.join("standalone/bin");
    std::fs::create_dir_all(&standalone).unwrap();
    std::os::unix::fs::symlink(&echo, standalone.join("codex")).unwrap();
    assert_eq!(resolve_engine(&PublicCommand::resolve("codex", standalone.as_os_str()).unwrap()).unwrap(), echo);
    // A wrapper with nothing native after it, or an env-node launcher without
    // node on this PATH, is refused rather than resolved elsewhere.
    assert!(resolve_engine(&PublicCommand::resolve("codex", wrappers.as_os_str()).unwrap()).is_err());
    let no_node = std::env::join_paths([wrappers.as_path(), bin.as_path()]).unwrap();
    assert!(resolve_engine(&PublicCommand::resolve("codex", &no_node).unwrap()).is_err());
}
#[test]
fn launch_runs_the_user_wrapper_prepended_to_path_then_the_node_image() {
    let sandbox = support::Sandbox::new();
    let (bin, runtime) = npm_install(&sandbox.parent, Path::new("/bin/echo"));
    let wrappers = sandbox.parent.join("user wrappers");
    let marker = sandbox.parent.join("wrapper-invocations");
    write_executable(&wrappers.join("codex"), format!(
        "#!/bin/sh\nprintf '%s|%s\\n' \"${{0##*/}}\" \"$1\" >> '{}'\nexec '{}' \"$@\"\n",
        marker.display(), bin.join("codex").display()).as_bytes());
    let path = std::env::join_paths([wrappers.as_path(), bin.as_path(), runtime.as_path(), Path::new("/usr/bin"), Path::new("/bin")]).unwrap();
    let command = PublicCommand::resolve("codex", &path).unwrap();
    let project = sandbox.parent.join("project");
    let (a, r, catalog, runtime) = codex_launch(&sandbox, &command, &project);
    let (_, plan) = plan(&a, &r, &catalog).unwrap();
    assert_eq!(plan.launcher.executable, wrappers.join("codex"));
    assert_eq!(plan.executable, Path::new("/bin/echo").canonicalize().unwrap());
    assert_eq!(runtime.engine, plan.executable);
    let script = team_agent_contract::host::shell::launch_script(&plan, &Default::default()).unwrap();
    let text = String::from_utf8(script.clone()).unwrap();
    assert!(text.contains(&format!("\nexport PATH='{}'\nexec 'codex' '--no-alt-screen' '--no-daemon'", path.to_str().unwrap())), "{text}");
    for forbidden in ["/usr/local/bin/codex", "/opt/homebrew", "node_modules", ".local/bin", "CODEX_REAL", "codex.js"] {
        assert!(!text.contains(forbidden), "{forbidden} in {text}");
    }
    assert!(!text.contains(&format!("exec '{}", plan.executable.display())), "the image is a fence, never exec'd");
    // Run the generated script with the real system shell: PATH lookup of bare
    // `codex` reaches the user wrapper, which execs the vendor launcher, whose
    // `env node` re-resolves through the exported PATH to the native image.
    std::fs::create_dir_all(&sandbox.root).unwrap();
    let launch = sandbox.parent.join("launch.sh");
    std::fs::write(&launch, &script).unwrap();
    let output = std::process::Command::new("/bin/sh").arg(&launch).output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(std::fs::read_to_string(&marker).expect("the user wrapper genuinely ran"), "codex|--no-alt-screen\n");
    let echoed = String::from_utf8(output.stdout).unwrap();
    assert!(echoed.starts_with(&format!("{} --no-alt-screen --no-daemon -c check_for_update_on_startup=false -c tui.status_line=[\"session-id\"] --model gpt-6-luna", bin.join("codex").display())), "{echoed}");
    assert!(echoed.contains("--dangerously-bypass-approvals-and-sandbox"));
}
/// The public npm launcher can replace itself with a native TUI at the same PID.
/// The shell stands in for node; the final image stays alive on its private PTY.
#[test]
#[ignore = "gated: needs CONTRACT_TMUX (absolute tmux); no installed provider or subscription"]
fn npm_exec_handoff_keeps_the_spawn_recoverable_and_stoppable() {
    use team_agent_contract::host::{
        clock::{Clock, RealClock}, files::ScopedDirectory,
        process::process_executable_path, tmux::{HostLimits, TmuxHost},
    };
    let tmux = PathBuf::from(std::env::var_os("CONTRACT_TMUX").expect("absolute tmux"));
    assert!(tmux.is_absolute());
    let lab = support::Sandbox::new();
    // On macOS /bin/sh itself execs bash. Keep the simulated Node distinct
    // from the wrapper and hold both version-probe stages long enough to sample.
    let interpreter = if cfg!(target_os = "macos") { "/bin/zsh" } else { "/bin/bash" };
    let (bin, runtime) = npm_install(&lab.parent, Path::new(interpreter));
    let image = lab.parent.join("vendor/lib/codex");
    let source = lab.parent.join("codex.rs");
    std::fs::write(&source, r#"fn main() {
        if std::env::args().nth(1).as_deref() == Some("--version") {
            std::thread::sleep(std::time::Duration::from_millis(100));
            println!("codex-cli 0.177.3");
        } else {
            let _ = std::io::stdin().read_line(&mut String::new());
        }
    }"#).unwrap();
    assert!(std::process::Command::new("rustc").arg(source).arg("-o").arg(&image).status().unwrap().success());
    write_executable(&bin.join("codex"), format!(
        "#!/usr/bin/env node\nif [ \"$1\" = --version ]; then /bin/sleep 0.05; fi\nexec '{}' \"$@\"\n",
        image.display()).as_bytes());
    let wrappers = lab.parent.join("user wrappers");
    let path = std::env::join_paths([&wrappers, &bin, &runtime]).unwrap();
    let marker = lab.parent.join("calls");
    write_executable(&wrappers.join("codex"), format!(
        "#!/bin/sh\nexport PATH='{}'\necho \"$1\" >> '{}'\nexec '{}' \"$@\"\n",
        path.to_str().unwrap(), marker.display(), bin.join("codex").display()).as_bytes());
    let command = PublicCommand::resolve("codex", &path).unwrap();
    let bounds = ReadBounds { deadline: Duration::from_secs(5), max_output_bytes: 65536 };
    let mut install = probe_runtime(&command, &lab.parent, &mut RealCommandRunner::default(), bounds).unwrap();
    install.native.platform = Platform::MacOs;
    let mut r = support::request(&lab.root, "worker");
    let directory = ScopedDirectory::create(&lab.root, r.identity.clone()).unwrap();
    r.provider = ID.into(); r.native = install.native.clone(); r.input_profile = Some(PROFILE.into());
    r.paths.launcher = install.launcher(); r.paths.executable = install.engine.clone();
    r.paths.cwd = resolve_cwd(&lab.parent).unwrap(); r.paths.candidate = std::env::current_exe().unwrap();
    r.model = Some("gpt-6-luna".into());
    let catalog = CatalogObservation { provider: ProviderId::new(ID).unwrap(), native: r.native.clone(),
        schema: CATALOG_SOURCE.schema.into(), models: parse_catalog(CATALOG.as_bytes()).unwrap() };
    let a = CodexAdapter::new(McpStdio { executable: r.paths.candidate.clone(), arguments: vec![], environment: BTreeMap::new() }).unwrap().with_runtime(install);
    let (resolved, launch) = plan(&a, &r, &catalog).unwrap();
    // W30: prompt and MCP are both arguments, so Codex plans and writes no owned file.
    assert!(launch.materialization.is_empty());
    let written = MaterializeReceipt { resources: vec![] };
    let limits = HostLimits { command_output: OutputLimits { stdout: 262144, stderr: 65536, stdin: 2097152 },
        max_script_bytes: 131072, max_capture_bytes: 262144, max_payload_bytes: 1048576,
        max_executable_bytes: 536870912, poll_interval: Duration::from_millis(20), columns: 120, rows: 40 };
    let mut host = TmuxHost::new(directory, tmux.clone(), limits, RealCommandRunner::default()).unwrap();
    let clock = RealClock::new();
    let deadline = || clock.now() + Duration::from_secs(5);
    let mut observed = None;
    let spawn = host.spawn_owned_observed(&CODEX_DESCRIPTOR, &resolved, &launch, &written, &clock, deadline(), &mut |obs| {
        observed = Some(obs.clone());
        Ok(())
    });
    let obs = observed.expect("the owned pane was journaled");
    let expected = image.canonicalize().unwrap();
    let until = deadline();
    while clock.now() < until && process_executable_path(obs.pane_pid).as_ref().ok() != Some(&expected) {
        clock.sleep(limits.poll_interval);
    }
    let running = process_executable_path(obs.pane_pid);
    let mut foreign = obs.clone();
    foreign.birth_identity = Some("another-birth".into());
    let refused = TmuxHost::recover_spawn(&foreign, tmux.clone(), limits, RealCommandRunner::default(), &clock, deadline());
    let recovered = TmuxHost::recover_spawn(&obs, tmux.clone(), limits, RealCommandRunner::default(), &clock, deadline());
    let stop = spawn.target.as_ref().map(|t| TmuxHost::preflight_stop(t, tmux.clone(), limits, RealCommandRunner::default(), &clock, deadline()));
    // Exercise both paths before cleanup, including on a red baseline with no usable target.
    let cleanup = std::process::Command::new(&tmux).arg("-S").arg(&obs.endpoint).args(["kill-session", "-t", &obs.session]).output().unwrap();
    assert!(cleanup.status.success());
    assert_eq!(running.unwrap(), expected);
    assert!(refused.is_err(), "a different birth cannot be adopted");
    let calls = std::fs::read_to_string(marker).unwrap();
    assert!(calls.contains("--version\n") && calls.matches("--no-alt-screen\n").count() == 1, "{calls}");
    assert!(spawn.problem.is_none(), "a live native handoff was not admitted: {:?}; recovery: {recovered:?}", spawn.problem);
    let target = spawn.target.unwrap();
    assert_eq!(target.process.identity.pid, obs.pane_pid);
    assert_eq!(recovered.unwrap().as_ref(), Some(&target));
    stop.unwrap().expect("the same live seat must remain stoppable");
}
#[test]
fn plan_carries_model_effort_bypass_mcp_and_exact_resume_without_startup_keys() {
    let sandbox = support::Sandbox::new();
    let image = sandbox.parent.join("vendor/lib/codex-native");
    write_executable(&image, b"controlled final native");
    let bin = sandbox.parent.join("vendor/bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::os::unix::fs::symlink(&image, bin.join("codex")).unwrap();
    let command = PublicCommand::resolve("codex", bin.as_os_str()).unwrap();
    let project = sandbox.parent.join("project");
    let (a, mut r, catalog, runtime) = codex_launch(&sandbox, &command, &project);
    assert_eq!(runtime.native.executable_sha256, digest(b"controlled final native"));
    r.role_effort = Some("max".into());
    let (_, plan) = plan(&a, &r, &catalog).unwrap();
    let args = strings(&plan);
    assert!(args.windows(2).any(|pair| pair == ["-c", "shell_environment_policy.inherit=\"all\""]));
    assert_eq!(&args[..8], ["--no-alt-screen", "--no-daemon", "-c", "check_for_update_on_startup=false", "-c", r#"tui.status_line=["session-id"]"#, "--model", "gpt-6-luna"]);
    assert_eq!(plan.cwd, r.paths.cwd.path);
    assert!(!args.iter().any(|arg| arg == "--add-dir"));
    assert_eq!(&args[8..10], ["-c".to_owned(), role_override("user\nproject\nrole\nTEAM")]);
    assert_eq!(args[11], "mcp_servers.team_orchestrator.command=\"/fake/candidate\"");
    assert!(args.ends_with(&["--dangerously-bypass-approvals-and-sandbox".into(), "-c".into(), "model_reasoning_effort=max".into()]));
    assert!(!args.iter().any(|arg| arg == "resume" || arg == "--last" || arg.contains("projects.") || arg == "--sandbox"));
    let trusted_cwd = format!("projects={{{}={{trust_level=\"trusted\"}}}}", serde_json::to_string(r.paths.cwd.path.to_str().unwrap()).unwrap());
    assert!(args.windows(2).any(|pair| pair == ["-c", trusted_cwd.as_str()]));
    assert_eq!(args.iter().filter(|arg| arg.starts_with("projects=")).count(), 1);
    assert_eq!(plan.carriers.model, CarrierUse::Specified(CarrierRef::Arguments(vec![6, 7])));
    assert_eq!(plan.carriers.prompt, CarrierUse::Specified(CarrierRef::Arguments(vec![8, 9])));
    assert!(matches!(&plan.carriers.mcp, CarrierUse::Specified(CarrierRef::Arguments(indices)) if indices.len() == 12 && indices[0] == 10));
    assert_eq!(plan.environment.remove, std::collections::BTreeSet::from(["CODEX_API_KEY".to_string(), "OPENAI_API_KEY".to_string()]));
    assert!(!plan.environment.set.contains_key("PATH") && !plan.environment.set.contains_key("CODEX_HOME"));
    assert!(plan.materialization.is_empty(), "the prompt is an argument; no owned file is planned");
    let mut sibling = r.clone();
    sibling.identity.seat = SeatId::new("sibling").unwrap();
    sibling.identity.instance = InstanceId::new("sibling-instance").unwrap();
    let sibling_plan = plan_ok(&a, &sibling, &catalog);
    assert_eq!(sibling_plan.cwd, plan.cwd);
    assert!(sibling_plan.materialization.is_empty());
    assert_eq!(plan.expected_session, ExpectedSession::CaptureAfterLaunch);
    // Effort is admitted per catalog model: luna lists max but not ultra.
    r.role_effort = Some("ultra".into());
    assert!(matches!(plan_err(&a, &r, &catalog), ContractError::EffortNotAvailableForModel));
    r.model = Some("gpt-6-sol".into());
    assert!(strings(&plan_ok(&a, &r, &catalog)).ends_with(&["-c".into(), "model_reasoning_effort=ultra".into()]));
    r.role_effort = None; r.bypass = false;
    let args = strings(&plan_ok(&a, &r, &catalog));
    assert!(!args.iter().any(|arg| arg.contains("dangerously") || arg.contains("model_reasoning_effort")));
    // Workspace trust does not grant permission bypass or another writable directory.
    assert!(args.windows(2).any(|pair| pair == ["--sandbox", "workspace-write"]));
    assert!(args.windows(2).any(|pair| pair == ["-c", trusted_cwd.as_str()]));
    // Model omission, hidden or invented IDs never launch.
    for model in [None, Some("codex-auto-review"), Some("gpt-6-luna-invented")] {
        r.model = model.map(Into::into);
        assert!(resolve_launch(&CODEX_DESCRIPTOR, &a.hooks(), &r, Some(&catalog)).is_err(), "{model:?}");
    }
    r.model = Some("gpt-6-luna".into());
    // Native project configuration is neither read nor overwritten by the planner.
    std::fs::create_dir_all(project.join(".codex")).unwrap();
    std::fs::write(project.join(".git"), b"controlled git marker").unwrap();
    std::fs::write(project.join(".codex/config.toml"), b"native settings, not read by the planner").unwrap();
    assert_eq!(plan_ok(&a, &r, &catalog).cwd, r.paths.cwd.path);
    assert_eq!(std::fs::read(project.join(".codex/config.toml")).unwrap(), b"native settings, not read by the planner");
    // A launcher other than the probed PATH route can never be planned.
    let mut wrong = r.clone(); wrong.paths.launcher.sha256 = digest(b"another entry");
    assert!(plan_ok_result(&a, &wrong, &catalog).is_err());
    // Exact resume: the native ID is the last operand of `codex resume`.
    let binding = ResumeBinding { provider: ProviderId::new(ID).unwrap(), native_session: NativeSessionId::new(SID).unwrap(), storage: SessionStorage::Local,
        cwd: r.paths.cwd.clone(), native: r.native.clone(), source: r.identity.clone(), origin: CaptureOrigin::CurrentNativeSession,
        evidence_kind: r.evidence_kind, evidence_sha256: digest(b"status card"), backing: None };
    let mut resume = r.clone(); resume.operation = Operation::Resume; resume.identity.generation = Generation(2);
    resume.resume = Some(ResumeRequest { binding, expected_source: r.identity.clone() });
    let resumed = plan_ok(&a, &resume, &catalog);
    let args = strings(&resumed);
    // Native 0.166.0's ResumeCwdMode::Current bypasses the cwd picker before
    // considering its recorded (possibly purged) session directory. This is
    // invocation-only: never select a numbered/Always item or edit user config.
    assert!(args.windows(2).any(|pair| pair == ["-c", "tui.resume_cwd=\"current\""]));
    assert_eq!(resumed.cwd, resume.paths.cwd.path);
    assert!(!strings(&plan_ok(&a, &r, &catalog)).iter().any(|arg| arg.starts_with("tui.resume_cwd=")));
    assert_eq!(args.first().map(String::as_str), Some("resume"));
    assert_eq!(args.last().map(String::as_str), Some(SID));
    resume.resume.as_mut().unwrap().binding.native_session = NativeSessionId::new("not-a-uuid").unwrap();
    assert!(plan_ok_result(&a, &resume, &catalog).is_err());
}
fn plan_ok_result(a: &CodexAdapter, r: &LaunchRequest, catalog: &CatalogObservation) -> Result<LaunchPlan, ContractError> { plan(a, r, catalog).map(|(_, plan)| plan) }
fn plan_ok(a: &CodexAdapter, r: &LaunchRequest, catalog: &CatalogObservation) -> LaunchPlan { plan_ok_result(a, r, catalog).unwrap() }
fn plan_err(a: &CodexAdapter, r: &LaunchRequest, catalog: &CatalogObservation) -> ContractError { plan_ok_result(a, r, catalog).err().unwrap() }

#[test]
fn r_codex_startup_wait_beneath_an_empty_composer_is_not_ready() {
    let frame = "──────────────────────────────────────\n› Ask Codex to do anything\n──────────────────────────────────────\nWaiting for startup · esc cancel";
    assert_eq!(interaction::surface(frame), InputSurface::Starting, "the native footer below the composer still blocks input");
}

#[test]
fn g_codex_conversation_text_is_not_a_startup_footer_and_dialogs_are_not_composers() {
    let frame = screen("We saw Waiting for startup · esc cancel earlier.", PLACEHOLDER);
    assert_eq!(interaction::surface(&frame), InputSurface::ComposerReady);
    let modal = ">_ Session status   v0.174.0\nOverview  Configuration  Session\n←/→ tabs · esc close";
    assert_eq!(interaction::surface(modal), InputSurface::ShellOrUnknown);
}

#[test]
fn surfaces_follow_the_bottom_prompt_row_and_never_key_a_modal() {
    assert_eq!(surface(&screen("", PLACEHOLDER)), InputSurface::ComposerReady);
    assert_eq!(surface(&screen("", "")), InputSurface::ComposerReady);
    assert_eq!(surface(&screen("• Working (3s • esc to interrupt)", PLACEHOLDER)), InputSurface::Busy);
    assert_eq!(surface(&screen("• Booting MCP server: team_x (0s • esc to interrupt) · 1 queued", PLACEHOLDER)), InputSurface::Busy);
    assert_eq!(surface(&screen("", "draft text")), InputSurface::ComposerContainsPaste);
    // The ultra-effort prompt glyph is still the composer.
    assert_eq!(surface(&screen("", PLACEHOLDER).replace("› Ask", "» Ask")), InputSurface::ComposerReady);
    // History turns above the composer also start with `›`.
    assert_eq!(surface(&screen("› 1. an earlier user turn\n  continued", PLACEHOLDER)), InputSurface::ComposerReady);
    // The startup draft is drawn while the session still loads.
    let loading = format!("  >_ OpenAI Codex (v0.160.1)\n     loading\n\n  Pull up a prompt.\n\n› {PLACEHOLDER}\n\n  ? for shortcuts\n");
    assert_eq!(surface(&loading), InputSurface::Starting);
    assert_eq!(surface(&loading.replace("  Pull up a prompt.", "  Resuming session…").replace("     loading", "     seat")), InputSurface::Starting);
    let update = "\n  Update available · 0.160.1 → 0.162.1\n  Release notes: https://github.com/openai/codex/releases/latest\n\n› 1. Update now (runs `npm install -g @openai/codex`)\n  2. Skip\n  3. Skip until next version\n\n  enter continue · esc skip\n";
    let trust = "\n  Folder access\n  /owned/cwd\n\n  Trust this folder? Codex can read, edit, and run files here,\n  subject to your permission settings.\n\n› 1. Trust and continue\n  2. Quit\n\n  enter continue · esc quit\n";
    let hooks = "\n  Hooks need review\n  2 hooks are new or changed.\n\n› 1. Review hooks\n  2. Trust all and continue\n\n  enter confirm · esc skip\n";
    for (text, predicate) in [(update, "codex-update-modal"), (trust, "codex-folder-trust-modal"), (hooks, "codex-hooks-review-modal")] {
        assert_eq!(surface(text), InputSurface::StartupRiskWarning);
        let observed = adapter().interpret(&frame(text.into(), Operation::OrdinarySend, None, PasteLatch::NeverSeen));
        assert_eq!(observed.predicate.as_deref(), Some(predicate));
        assert_ne!(observed.surface, InputSurface::ComposerReady);
    }
    let approval = "\n  Would you like to run the following command?\n\n  $ rm -rf build\n\n› 1. Yes, proceed (y)\n  2. No, and tell Codex what to do differently (esc)\n";
    assert_eq!(surface(approval), InputSurface::ShellOrUnknown);
    assert_eq!(surface("plain shell $ "), InputSurface::ShellOrUnknown);
    // Wrong profile never yields a surface.
    let mut wrong = frame(screen("", PLACEHOLDER), Operation::OrdinarySend, None, PasteLatch::NeverSeen); wrong.profile_id = "other".into();
    assert_eq!(adapter().interpret(&wrong).surface, InputSurface::ShellOrUnknown);
}
#[test]
fn inline_paste_is_seen_by_its_token_and_accepted_only_from_history() {
    let composer = format!("{HEADER}\n  \n  Compute 123 * 45.\n  \n  {TOKEN}");
    let pasted = frame(screen("", &composer), Operation::OrdinarySend, Some(StepKind::Paste), PasteLatch::NeverSeen);
    let observed = adapter().interpret(&pasted);
    assert_eq!(observed.surface, InputSurface::ComposerContainsPaste);
    assert_eq!(observed.paste_latch, PasteLatch::Seen { native_identity: TOKEN.into() });
    assert_eq!(observed.current_attempt, pasted.attempt);
    // A replayed token already on screen before this paste is not this input.
    let mut replay = pasted.clone(); replay.baseline.as_mut().unwrap().text = screen(&format!("› {TOKEN}"), PLACEHOLDER);
    assert_eq!(adapter().interpret(&replay).paste_latch, PasteLatch::NeverSeen);
    let history = format!("› {HEADER}\n  \n  Compute 123 * 45.\n  \n  {TOKEN}\n\n• Working (0s • esc to interrupt)");
    let submitted = frame(screen(&history, PLACEHOLDER), Operation::OrdinarySend, Some(StepKind::InitialSubmit), observed.paste_latch.clone());
    let accepted = adapter().interpret(&submitted);
    assert_eq!(accepted.surface, InputSurface::NativeAccepted);
    assert_eq!(accepted.paste_latch, PasteLatch::Gone { native_identity: TOKEN.into() });
    // The token still in the composer (Enter not consumed) is not acceptance.
    let held = frame(screen("", &composer), Operation::OrdinarySend, Some(StepKind::InitialSubmit), observed.paste_latch);
    assert_ne!(adapter().interpret(&held).surface, InputSurface::NativeAccepted);
}
#[test]
fn folded_paste_is_bound_to_this_attempt_and_accepted_by_the_full_token() {
    let folded = "[Pasted Content 1234 chars]";
    let mut pasted = frame(screen("", folded), Operation::FirstBusiness, Some(StepKind::Paste), PasteLatch::NeverSeen);
    pasted.input.as_mut().unwrap().bytes = 1290;
    let observed = adapter().interpret(&pasted);
    assert_eq!(observed.surface, InputSurface::ComposerContainsPaste);
    let PasteLatch::Seen { native_identity } = &observed.paste_latch else { panic!("{:?}", observed.paste_latch) };
    assert!(native_identity.starts_with("codex-owned-paste-v1:"));
    assert_eq!((observed.current_message.as_ref(), observed.current_attempt.as_ref()), (pasted.message.as_ref(), pasted.attempt.as_ref()));
    for case in 0..7 {
        let mut bad = pasted.clone();
        match case {
            0 => bad.after_step = None,
            1 => bad.input.as_mut().unwrap().bytes = 1233, // more characters than payload bytes
            2 => bad.text = screen("", "[Pasted Content 999 chars]"), // never folded at this size
            3 => bad.baseline.as_mut().unwrap().text = screen("", "unsent draft"),
            4 => bad.baseline.as_mut().unwrap().scope.identity.generation = Generation(9),
            5 => bad.attempt = None,
            _ => bad.text = screen("", "[Pasted Content 1234 chars] typed suffix"),
        }
        assert!(matches!(adapter().interpret(&bad).paste_latch, PasteLatch::NeverSeen), "case {case}");
    }
    let history = format!("› {HEADER}\n  …\n  {TOKEN}\n\n• Working (1s • esc to interrupt)");
    let mut submitted = pasted.clone(); submitted.text = screen(&history, PLACEHOLDER);
    submitted.after_step = Some(StepKind::InitialSubmit); submitted.paste_latch = observed.paste_latch.clone();
    let accepted = adapter().interpret(&submitted);
    assert_eq!(accepted.surface, InputSurface::NativeAccepted);
    assert!(matches!(accepted.paste_latch, PasteLatch::Gone { .. }));
    // Without the full token in history the folded submit stays unresolved.
    submitted.text = screen("› [Pasted Content 1234 chars]\n\n• Working (1s • esc to interrupt)", PLACEHOLDER);
    assert_ne!(adapter().interpret(&submitted).surface, InputSurface::NativeAccepted);
}
#[test]
fn status_control_is_typed_then_accepted_only_by_a_new_card_for_this_cwd() {
    let typed = frame(screen("", "/status"), Operation::SessionInspect, Some(StepKind::Paste), PasteLatch::NeverSeen);
    let seen = adapter().interpret(&typed);
    assert_eq!(seen.paste_latch, PasteLatch::Seen { native_identity: "/status".into() });
    let mut card = frame(screen(&status("/owned/cwd", SID), PLACEHOLDER), Operation::SessionInspect, Some(StepKind::InitialSubmit), seen.paste_latch.clone());
    assert_eq!(adapter().interpret(&card).surface, InputSurface::NativeAccepted);
    for bad in [status("/other/cwd", SID), status("/owned/cwd", "not-a-uuid")] {
        card.text = screen(&bad, PLACEHOLDER);
        assert_ne!(adapter().interpret(&card).surface, InputSurface::NativeAccepted);
    }
    // An old card already in the baseline is not this control's result.
    card.text = screen(&status("/owned/cwd", SID), PLACEHOLDER);
    card.baseline.as_mut().unwrap().text = card.text.clone();
    assert_ne!(adapter().interpret(&card).surface, InputSurface::NativeAccepted);
    let exit = adapter().interpret(&frame(screen("", "/exit"), Operation::Stop, Some(StepKind::Paste), PasteLatch::NeverSeen));
    assert_eq!(exit.paste_latch, PasteLatch::Seen { native_identity: "/exit".into() });
}
#[test]
fn historical_status_cards_are_readable_but_not_startup_session_evidence() {
    let text = screen(&format!("› Session: 11111111-1111-1111-1111-111111111111\n\n{}", status("/owned/cwd", SID)), PLACEHOLDER);
    let cwd = Path::new("/owned/cwd");
    let (id, version) = session_id(&text, cwd).unwrap();
    assert_eq!((id.as_str(), version.as_str()), (SID, "0.160.1"));
    for version in ["0.160.1", "0.162.1"] {
        assert!(adapter().bind(&evidence(text.clone(), version)).is_err(), "transcript history is not a current footer");
    }
    let older = format!("{}\n\n{}", status("/owned/cwd", "22222222-2222-2222-2222-222222222222"), status("/owned/cwd", SID));
    assert_eq!(session_id(&screen(&older, PLACEHOLDER), cwd).unwrap().0.as_str(), SID);
    let duplicate = status("/owned/cwd", SID).replace("  Agents.md:", &format!("  Session:         {SID}\n  Agents.md:"));
    for bad in [screen("", PLACEHOLDER), screen(&status("/wrong/cwd", SID), PLACEHOLDER), screen(&duplicate, PLACEHOLDER)] {
        assert!(session_id(&bad, cwd).is_err());
        assert!(adapter().bind(&evidence(bad, "0.160.1")).is_err());
    }
    let rule = "─".repeat(120);
    let mut forged = evidence(format!("{rule}\n› {PLACEHOLDER}\n{rule}\n  {SID}\n  ← for agents · ? for shortcuts"), "0.174.0");
    forged.origin = CaptureOrigin::ExplicitResumeLaunch;
    assert!(adapter().bind(&forged).is_err());
}

#[test]
fn r_codex_binds_the_current_native_footer_before_the_first_business_turn() {
    let rule = "─".repeat(120);
    let frame = format!("{rule}\n› {PLACEHOLDER}\n{rule}\n  {SID}\n  ← for agents · ? for shortcuts");
    let binding = adapter().bind(&evidence(frame, "0.174.0")).expect("a native footer in the current fenced generation is positive session evidence");
    assert_eq!(binding.native_session.as_str(), SID);
}

// Codex 0.177.3, no colour: no horizontal rules; the UUID and navigation
// are BELOW the editor. These are terminal captures, not a /status card.
fn borderless(editor: &str, hint: &str) -> String {
    format!("  >_ OpenAI Codex (v0.177.3)\n     /owned/cwd\n\n› {editor}\n\n  {SID}\n  {hint}\n")
}

#[test]
fn borderless_codex_empty_editor_excludes_the_session_line() {
    for hint in ["← for agents · ? for shortcuts     ⚠ 1 warning · f2 to view", "← for agents", "? for shortcuts"] {
        let screen = borderless(PLACEHOLDER, hint);
        assert_eq!(surface(&screen), InputSurface::ComposerReady, "empty editor: {screen:?}");
        assert_eq!(complete_composer_status(&screen), Some((false, String::new())));
        let busy = screen.replace("› ", "• Working (3s • esc to interrupt)\n\n» ");
        assert_eq!(surface(&busy), InputSurface::Busy);
    }
}

#[test]
fn borderless_codex_binds_only_the_current_native_footer() {
    let screen = borderless(PLACEHOLDER, "← for agents · ? for shortcuts     ⚠ 2 warnings · f2 to view");
    let mut proof = evidence(format!("› old turn: 11111111-1111-1111-1111-111111111111\n{screen}"), "0.177.3");
    proof.scope.session = None;
    let bound = adapter().bind(&proof).expect("the complete native footer identifies this fresh launch");
    assert_eq!(bound.native_session.as_str(), SID);
    assert_eq!(bound.source, proof.scope.identity);
}

#[test]
fn borderless_codex_drafts_including_a_fake_footer_are_never_empty() {
    for draft in [
        "unfinished",
        "\n  unfinished continuation",
        SID,
        &format!("\n  {SID}"),
        &format!("a draft\n\n  {SID}\n  ← for agents · ? for shortcuts"),
    ] {
        let screen = borderless(draft, "← for agents · ? for shortcuts");
        assert_eq!(surface(&screen), InputSurface::ComposerContainsPaste, "{screen:?}");
        assert!(adapter().bind(&evidence(screen, "0.177.3")).is_err());
    }
}

#[test]
fn borderless_codex_rejects_corrupt_or_unproven_footer_evidence() {
    let screen = borderless(PLACEHOLDER, "← for agents · ? for shortcuts");
    for bad in [
        screen.replace(SID, &SID[..24]),
        screen.replace(SID, &format!("{SID}\n  {SID}")),
        screen.replace("  ← for agents · ? for shortcuts", ""),
        screen.replace("  ← for agents", "  forged"),
        screen.replace("› ", "────────\n› "),
        screen.replace("  ←", "  Waiting for startup · esc cancel\n  ←"),
        format!("{screen}  foreign line\n"),
    ] {
        assert!(!matches!(surface(&bad), InputSurface::Busy | InputSurface::ComposerReady), "{bad:?}");
        assert!(adapter().bind(&evidence(bad, "0.177.3")).is_err());
    }
    let mut proof = evidence(screen, "0.177.3");
    proof.evidence_sha256 = digest(b"stale");
    assert!(adapter().bind(&proof).is_err());
    proof.evidence_sha256 = digest(&proof.record);
    proof.origin = CaptureOrigin::ExplicitResumeLaunch;
    assert!(adapter().bind(&proof).is_err());
}

#[test]
fn g_codex_chat_draft_modal_and_truncated_session_text_do_not_bind() {
    let rule = "─".repeat(120);
    for frame in [
        format!("Note from a user:\n  {SID}\n{rule}\n› {PLACEHOLDER}\n{rule}\n  ? for shortcuts"),
        format!("{rule}\n› {SID}\n{rule}\n  ? for shortcuts"),
        format!(">_ Session status   v0.174.0\nOverview Configuration Session\n  {SID}\n  esc close"),
        format!("{rule}\n› {PLACEHOLDER}\n{rule}\n  {}…", &SID[..20]),
        format!("{rule}\n› {PLACEHOLDER}\n{rule}\n  {SID}"),
        format!("{rule}\n› {PLACEHOLDER}\n{rule}\n  {SID}\n  unrelated transcript content"),
        format!("{rule}\n› {PLACEHOLDER}\n  an existing draft continues here\n{rule}\n  {SID}\n  ← for agents · ? for shortcuts"),
    ] {
        assert!(adapter().bind(&evidence(frame.clone(), "0.174.0")).is_err(), "non-footer evidence bound: {frame}");
    }
}

#[test]
fn semantic_reader_maps_only_busy_and_ready() {
    let read = |text: &str| adapter().read(&NativeRecord { scope: scope(1), kind: NativeRecordKind::Surface, bytes: text.as_bytes().to_vec() }).outcome;
    assert_eq!(read(&screen("• Working (3s • esc to interrupt)", PLACEHOLDER)), ProbeOutcome::Observed(SemanticEvidence::Busy));
    assert_eq!(read(&screen("", PLACEHOLDER)), ProbeOutcome::Observed(SemanticEvidence::Idle));
    assert!(matches!(read("plain"), ProbeOutcome::Unknown(_)));
}

#[test]
fn native_fork_names_the_parent_id_in_the_canonical_project_cwd() {
    let sandbox = support::Sandbox::new();
    let image = sandbox.parent.join("vendor/lib/codex-native");
    write_executable(&image, b"controlled final native");
    let bin = sandbox.parent.join("vendor/bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::os::unix::fs::symlink(&image, bin.join("codex")).unwrap();
    let command = PublicCommand::resolve("codex", bin.as_os_str()).unwrap();
    let project = sandbox.parent.join("project");
    let (a, parent, catalog, _) = codex_launch(&sandbox, &command, &project);
    // Parent and child retain the same framework-owned project identity.
    let source = ResumeBinding { provider: ProviderId::new(ID).unwrap(), native_session: NativeSessionId::new(SID).unwrap(), storage: SessionStorage::Local,
        cwd: parent.paths.cwd.clone(), native: parent.native.clone(),
        source: parent.identity.clone(), origin: CaptureOrigin::CurrentNativeSession, evidence_kind: parent.evidence_kind,
        evidence_sha256: digest(b"parent session"), backing: None };
    let mut r = parent.clone();
    r.identity.seat = SeatId::new("worker-fork").unwrap();
    r.identity.instance = InstanceId::new("fork-1").unwrap();
    r.operation = Operation::NativeNewSeat;
    let request = ForkRequest { mode: ForkMode::NativeNewSeat, auth: r.auth, source: source.clone(), expected_source: parent.identity.clone(),
        target: r.identity.clone(), target_native_session: None, target_backing: None, channel: r.channel, input_profile: r.input_profile.clone(),
        cwd: r.paths.cwd.clone(), native: r.native.clone(), evidence_kind: r.evidence_kind, selected_turn: None,
        operation_id: OperationId::new("fork-1").unwrap() };
    r.fork = Some(Box::new(resolve_fork(&CODEX_DESCRIPTOR, &a.hooks(), &request).unwrap()));
    let built = plan_ok(&a, &r, &catalog);
    let args = strings(&built);
    // `codex fork ... <uuid>` resolves the parent by ID; the child thread is new.
    assert_eq!(args[0], "fork");
    assert_eq!(args.last().map(String::as_str), Some(SID));
    assert!(!args.iter().any(|arg| arg == "resume"));
    assert_eq!(built.expected_session, ExpectedSession::CaptureAfterNativeFork { parent: source.native_session.clone() });
    // The child is captured after launch: a framework-preassigned child is refused.
    let mut preassigned = r.clone(); preassigned.preassigned_session = Some(NativeSessionId::new(SID).unwrap());
    assert!(plan_ok_result(&a, &preassigned, &catalog).is_err());
    // A same-seat target is never a new-seat fork.
    let mut same = request.clone(); same.target = parent.identity.clone();
    assert!(resolve_fork(&CODEX_DESCRIPTOR, &a.hooks(), &same).is_err());
}

// W30 codex leaf: the role prompt is one `-c developer_instructions=<JSON string>`
// right after `--model <id>` on fresh, resume and native fork; nothing is materialized.
fn role_override(prompt: &str) -> String {
    format!(
        "developer_instructions={}",
        serde_json::to_string(prompt).unwrap()
    )
}
fn after_model(args: &[String]) -> Vec<String> {
    let model = args.iter().position(|arg| arg == "--model").unwrap();
    args[model + 2..model + 4].to_vec()
}
fn codex_fixture(sandbox: &support::Sandbox) -> (CodexAdapter, LaunchRequest, CatalogObservation) {
    let image = sandbox.parent.join("vendor/lib/codex-native");
    write_executable(&image, b"controlled final native");
    let bin = sandbox.parent.join("vendor/bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::os::unix::fs::symlink(&image, bin.join("codex")).unwrap();
    let command = PublicCommand::resolve("codex", bin.as_os_str()).unwrap();
    let (a, r, catalog, _) = codex_launch(sandbox, &command, &sandbox.parent.join("project"));
    (a, r, catalog)
}
#[test]
fn r_codex_role_prompt_is_one_developer_instructions_override_on_fresh_resume_and_fork() {
    let sandbox = support::Sandbox::new();
    let (a, r, catalog) = codex_fixture(&sandbox);
    let prompt = r.prompt.clone().unwrap();
    let expected = vec!["-c".to_owned(), role_override(&prompt)];
    let fresh = plan_ok(&a, &r, &catalog);
    let args = strings(&fresh);
    assert_eq!(
        after_model(&args),
        expected,
        "fresh: the role rides the native developer slot: {args:?}"
    );
    assert_eq!(
        args.iter()
            .filter(|arg| arg.starts_with("developer_instructions="))
            .count(),
        1
    );
    let at = args.iter().position(|arg| arg == "--model").unwrap() + 2;
    assert_eq!(
        fresh.carriers.prompt,
        CarrierUse::Specified(CarrierRef::Arguments(vec![at, at + 1]))
    );
    assert!(
        fresh.materialization.is_empty(),
        "no prompt file: {:?}",
        fresh
            .materialization
            .iter()
            .map(|m| m.path.relative())
            .collect::<Vec<_>>()
    );
    let binding = ResumeBinding {
        provider: ProviderId::new(ID).unwrap(),
        native_session: NativeSessionId::new(SID).unwrap(),
        storage: SessionStorage::Local,
        cwd: r.paths.cwd.clone(),
        native: r.native.clone(),
        source: r.identity.clone(),
        origin: CaptureOrigin::CurrentNativeSession,
        evidence_kind: r.evidence_kind,
        evidence_sha256: digest(b"status card"),
        backing: None,
    };
    let mut resume = r.clone();
    resume.operation = Operation::Resume;
    resume.identity.generation = Generation(2);
    resume.resume = Some(ResumeRequest {
        binding: binding.clone(),
        expected_source: r.identity.clone(),
    });
    let resumed = plan_ok(&a, &resume, &catalog);
    let args = strings(&resumed);
    assert_eq!(args.first().map(String::as_str), Some("resume"));
    assert_eq!(
        after_model(&args),
        expected,
        "resume carries the same prompt again: {args:?}"
    );
    assert!(resumed.materialization.is_empty());
    let mut fork = r.clone();
    fork.identity.seat = SeatId::new("worker-fork").unwrap();
    fork.identity.instance = InstanceId::new("fork-1").unwrap();
    fork.operation = Operation::NativeNewSeat;
    let request = ForkRequest {
        mode: ForkMode::NativeNewSeat,
        auth: fork.auth,
        source: binding,
        expected_source: r.identity.clone(),
        target: fork.identity.clone(),
        target_native_session: None,
        target_backing: None,
        channel: fork.channel,
        input_profile: fork.input_profile.clone(),
        cwd: fork.paths.cwd.clone(),
        native: fork.native.clone(),
        evidence_kind: fork.evidence_kind,
        selected_turn: None,
        operation_id: OperationId::new("fork-1").unwrap(),
    };
    fork.fork = Some(Box::new(
        resolve_fork(&CODEX_DESCRIPTOR, &a.hooks(), &request).unwrap(),
    ));
    let forked = plan_ok(&a, &fork, &catalog);
    let args = strings(&forked);
    assert_eq!(args.first().map(String::as_str), Some("fork"));
    assert_eq!(
        after_model(&args),
        expected,
        "a native fork carries it too: {args:?}"
    );
    assert!(forked.materialization.is_empty());
}
#[test]
fn r_codex_launch_needs_no_materialize_hook() {
    let sandbox = support::Sandbox::new();
    let (a, r, catalog) = codex_fixture(&sandbox);
    let mut hooks = a.hooks();
    hooks.materialize = HookBinding::NotRequired(Reason {
        code: "witness-no-owned-file",
        message: "prompt and MCP are both arguments",
    });
    for operation in [
        Operation::Fresh,
        Operation::Resume,
        Operation::NativeNewSeat,
    ] {
        validate_descriptor(&CODEX_DESCRIPTOR, &hooks, operation)
            .unwrap_or_else(|error| panic!("{operation:?} must not require H3: {error:?}"));
    }
    resolve_launch(&CODEX_DESCRIPTOR, &hooks, &r, Some(&catalog))
        .expect("an Argv prompt with Argv MCP needs no H3");
}
#[test]
fn r_codex_role_prompt_with_a_disallowed_control_character_is_refused_before_launch() {
    let sandbox = support::Sandbox::new();
    let (a, mut r, catalog) = codex_fixture(&sandbox);
    r.prompt = Some("role\u{7}bell".into());
    assert!(matches!(
        plan_err(&a, &r, &catalog),
        ContractError::Invalid("Codex TOML control character")
    ));
    r.prompt = Some("line\nnext\r\ttab \"quoted\" 中文".into());
    let args = strings(&plan_ok(&a, &r, &catalog));
    assert_eq!(
        after_model(&args),
        vec![
            "-c".to_owned(),
            role_override("line\nnext\r\ttab \"quoted\" 中文")
        ]
    );
}
#[test]
fn r_codex_first_business_message_never_carries_the_prompt() {
    use team_agent_contract::orchestration::{
        physical::prepare_business_envelope, supervisor::DeliveryJob,
    };
    let sandbox = support::Sandbox::new();
    let mut store = sandbox.store();
    let target = support::start(
        &mut store,
        &mut support::FakeHost::default(),
        &mut support::FakeIo::new("pure-message"),
        "worker",
    )
    .target;
    let mut job = DeliveryJob {
        target,
        envelope: LogicalEnvelope {
            message: MessageId::new("message-real").unwrap(),
            sender: SeatId::new("leader").unwrap(),
            task: None,
            content: "only sender text\n中文".into(),
        },
        attempt: AttemptId::new("attempt-real").unwrap(),
        operation: Operation::FirstBusiness,
        channel: Channel::Tmux,
        policy_sha256: POLICY,
    };
    for operation in [Operation::FirstBusiness, Operation::OrdinarySend] {
        job.operation = operation;
        for prompt in [None, Some("# Team Agent instruction layer: Role\n\nROLE")] {
            let prepared = prepare_business_envelope(&CODEX_DESCRIPTOR, &job, prompt)
                .unwrap_or_else(|error| panic!("{operation:?} {prompt:?}: a Codex message is never gated on a prompt: {error:?}"));
            assert_eq!(prepared.rendered(), "Team Agent message from leader:\n\nonly sender text\n中文\n\n[team-agent-token:message-real]");
        }
    }
}
