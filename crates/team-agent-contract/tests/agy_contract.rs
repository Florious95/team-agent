//! Antigravity CLI (`agy` 1.5.22) leaf witnesses, written from the two agy leaf L2s: launch
//! (descriptor, probes, catalog, plan, owned files, status-line command) and screen (surfaces,
//! folded paste, acceptance, startup risks, session binding). Frames follow the Step-1 captures
//! with the account banner removed. Controlled fixtures, not a native Team G1–G5 run.
#![cfg(unix)]
mod support;
use std::{collections::{BTreeMap, BTreeSet}, os::unix::fs::PermissionsExt, path::{Path, PathBuf}, time::Duration};
use team_agent_contract::contract::{delivery::*, descriptor::*, hooks::*, plan::*, probe::*, session::*, types::*};
use team_agent_contract::host::{command::*, digest, process::resolve_cwd};
use team_agent_contract::providers::agy::{
    agent_name, catalog::parse_catalog, interaction::{session_id, surface}, native::{parse_version, probe_launcher, probe_runtime},
    server_name, AgyAdapter, McpStdio, AGY_DESCRIPTOR, CATALOG_SOURCE, CONTROLS, ID, PROFILES,
};

const SID: &str = "239067d5-7e8b-444e-8a1c-c7175b77b2be";
const HEADER: &str = "Team Agent message from leader:";
const PLACEHOLDER: &str = "> Auto mode: edits & safe commands auto-approved (shift+tab to cycle)";
const FULL_CATALOG: &str = "Fetching available models...\ngemini-4-neon-high\tGemini Neon (High)\ngemini-4-neon-low\tGemini Neon (Low)\ngemini-4-carbon-low\tGemini Carbon (Low)\ngemini-helium-high\tGemini Helium (High)\ngemini-helium-low\tGemini Helium (Low)\ngemini-pro-orchestrator\tOrchestrator (Carbon)\nclaude-opus-5-5-high\tClaude Opus 5.5 (High)\n";
const SHORT_CATALOG: &str = "Fetching available models...\ngemini-4-hydrogen-high\tGemini Hydrogen (High)\ngemini-helium-high\tGemini Helium (High)\ngemini-helium-low\tGemini Helium (Low)\n";

fn mcp() -> McpStdio {
    McpStdio { executable: "/fake/candidate".into(), arguments: vec!["contract-mcp".into(), "a b/中文".into()],
        environment: BTreeMap::from([("OWNED_VALUE".into(), "quoted \"text\"".into())]) }
}
fn adapter() -> AgyAdapter { AgyAdapter::new(mcp()).unwrap() }
fn identity() -> InstanceIdentity {
    InstanceIdentity { scope: ScopeId::new("scope").unwrap(), seat: SeatId::new("worker").unwrap(), instance: InstanceId::new("instance").unwrap(), generation: Generation(1) }
}
fn scope(sequence: u64) -> EvidenceScope {
    EvidenceScope { identity: identity(), endpoint: "/owned/tmux.sock".into(), pane: "%0".into(), binding: "owned".into(), session: None,
        sequence, observed_at: Duration::from_millis(sequence * 100), valid_for: Duration::from_secs(2), source: "controlled-fixture".into() }
}
fn rule() -> String { "─".repeat(160) }
fn status_row(session: &str) -> String { format!("team-agent-seat {} session={session}", server_name(&identity())) }
/// Banner, history, the row directly above the top rule (spinner or blank), the ruled composer,
/// then the status row under the bottom rule.
fn screen(history: &str, busy: Option<&str>, composer: &str, status: &str) -> String {
    format!("                Antigravity CLI 1.5.22\n                Gemini Helium (High)\n  Code freeze, the fun kind.\n\n{history}\n\n{}\n{}\n{composer}\n{}\n{status}\n",
        busy.unwrap_or(""), rule(), rule())
}
fn ready() -> String { screen("", None, PLACEHOLDER, &status_row("")) }
fn shape(lines: usize) -> InputShape { InputShape { sha256: digest(b"immutable input"), bytes: 81 * 70, lines, first_line: HEADER.into() } }
/// A business frame for this attempt; `lines` is the payload's line count.
fn frame(text: String, after: Option<StepKind>, lines: usize) -> CaptureFrame {
    CaptureFrame { scope: scope(2), text, cwd: Some("/owned/cwd".into()), input: Some(shape(lines)),
        baseline: Some(CaptureBaseline { scope: scope(1), text: ready() }), profile_id: PROFILES[0].id.into(), operation: Operation::FirstBusiness,
        message: Some(MessageId::new("message-1").unwrap()), attempt: Some(AttemptId::new("attempt-1").unwrap()), after_step: after, paste_latch: PasteLatch::NeverSeen }
}
fn evidence(text: String) -> ScopedSessionEvidence {
    ScopedSessionEvidence { scope: scope(1), provider: ProviderId::new(ID).unwrap(),
        native: NativeIdentity { version: "1.5.22".into(), harness: "agy".into(), ui: "tui".into(), platform: Platform::MacOs, executable_sha256: digest(b"native") },
        cwd: CwdIdentity { path: "/owned/cwd".into(), identity: digest(b"cwd") }, origin: CaptureOrigin::CurrentNativeSession,
        evidence_kind: EvidenceKind::Fixture, evidence_sha256: digest(text.as_bytes()), record: text.into_bytes() }
}

// ---------------------------------------------------------------- descriptor and profile

#[test]
fn descriptor_declares_every_facet_and_ignores_effort_because_the_model_id_carries_it() {
    let d = &AGY_DESCRIPTOR;
    assert_eq!(ID, "agy_tui");
    assert_eq!((d.identity.id, d.identity.display_name, d.identity.binary), ("agy_tui", "Antigravity CLI", "agy"));
    assert_eq!(d.identity.aliases, &["agy"]);
    assert!(matches!(d.identity.leader, Support::Unverified(_)), "the leader is the team-agent agy launcher, not this leaf");
    assert_eq!(d.model.selection, Support::Supported(ModelSelection::ExactCatalogId));
    assert_eq!(d.model.omitted, OmittedModel::Reject);
    for admission in &d.effort.admission {
        assert!(matches!(admission, EffortAdmission::IgnoreWithReason(reason) if reason.code == "agy-effort-in-model-id"), "{admission:?}");
    }
    assert!(!d.effort.inherit_team_default);
    assert_eq!(d.auth.subscription, Support::Supported(AuthMechanism::NativeExistingSession));
    assert!(matches!(d.auth.official_api, Support::Unsupported(_)) && matches!(d.auth.compatible_api, Support::Unsupported(_)));
    assert_eq!(d.prompt.carrier, Support::Supported(PromptCarrier::ScopedFile));
    assert_eq!(d.mcp.carrier, Support::Supported(McpCarrier::ScopedConfig));
    assert_eq!(d.tool_names.naming, Support::Supported(ToolNaming::RuntimeBound));
    assert_eq!(d.session.fresh, FreshSession::CaptureAfterLaunch);
    assert_eq!(d.session.resume, Support::Supported(ResumeMode::ExactId));
    let a = adapter();
    let hooks = a.hooks();
    for operation in [Operation::Catalog, Operation::Fresh, Operation::Resume, Operation::FirstBusiness, Operation::Stop] {
        validate_descriptor(d, &hooks, operation).unwrap();
    }
    for operation in [Operation::NativeNewSeat, Operation::NewSeatFullSnapshot, Operation::InWindowBranch] {
        assert!(validate_descriptor(d, &hooks, operation).is_err(), "fork is not admitted: {operation:?}");
    }
    hooks.catalog.require("H1").unwrap(); hooks.plan.require("H2").unwrap(); hooks.materialize.require("H3").unwrap();
    hooks.session.require("H4").unwrap(); hooks.semantic.require("H5").unwrap(); hooks.interaction.require("H6").unwrap();
}

#[test]
fn business_profile_is_one_bracketed_paste_and_one_enter_and_stop_is_slash_exit() {
    assert_eq!(PROFILES.len(), 1, "no startup profile");
    let profile = &PROFILES[0];
    assert_eq!((profile.id, profile.harness, profile.ui), ("agy-tui-v1", "agy", "tui"));
    assert_eq!(profile.platform, Platform::MacOs);
    assert_eq!(profile.channel, Channel::Tmux);
    for operation in [Operation::FirstBusiness, Operation::OrdinarySend, Operation::Stop] { assert!(profile.operations.contains(&operation), "{operation:?}"); }
    let policy = profile.policy.require("business").unwrap();
    policy.validate().unwrap();
    assert_eq!(policy.paste_mode, PasteMode::Bracketed);
    assert_eq!(policy.initial_submit, PhysicalKey::Enter);
    assert!(policy.confirmation_steps.is_empty() && policy.queue_flush.is_empty());
    assert_eq!(policy.retry_budget, RetryBudget::Never);
    assert_eq!(policy.max_submit_keys, 1);
    assert!(policy.timing.paste_to_submit_floor >= Duration::from_millis(100));
    assert!(CONTROLS.iter().any(|control| control.operation == Operation::Stop && control.command == "/exit"));
    assert!(!CONTROLS.iter().any(|control| control.operation == Operation::SessionInspect), "agy has no session inspection command");
}

// ---------------------------------------------------------------- version and catalog

#[test]
fn version_is_exactly_major_minor_patch_and_bad_replies_are_bounded() {
    for (stdout, want) in [("1.5.22\n", "1.5.22"), ("  2.0.0  \n", "2.0.0"), ("10.11.0\n", "10.11.0")] {
        assert_eq!(parse_version(stdout.as_bytes()).unwrap(), want);
    }
    for bad in ["1.5", "v1.5.22", "agy 1.5.22", "01.5.22", "1.05.22", "1.5.22 (abc)", "1.5.22\nextra", "1.5.x", ""] {
        assert!(parse_version(bad.as_bytes()).is_err(), "{bad:?}");
    }
    let error = parse_version(&[b'x'; 900]).unwrap_err().to_string();
    assert!(error.contains("invalid agy version"), "{error}");
    assert!(error.len() < 450, "the reply is cut to 256 bytes: {error}");
}

#[test]
fn catalog_keeps_exact_tab_separated_ids_per_reading_and_refuses_anything_else() {
    let ids = |text: &str| parse_catalog(text.as_bytes()).unwrap().into_iter().map(|record| record.id).collect::<Vec<_>>();
    assert_eq!(ids(FULL_CATALOG), ["gemini-4-neon-high", "gemini-4-neon-low", "gemini-4-carbon-low", "gemini-helium-high", "gemini-helium-low", "gemini-pro-orchestrator", "claude-opus-5-5-high"]);
    // Another signed-in account answers a different list; each reading stands alone.
    assert_eq!(ids(SHORT_CATALOG), ["gemini-4-hydrogen-high", "gemini-helium-high", "gemini-helium-low"]);
    assert_eq!(ids(&SHORT_CATALOG.replace("Fetching available models...\n", "")).len(), 3, "the fetching line is optional");
    assert!(parse_catalog(SHORT_CATALOG.as_bytes()).unwrap().iter().all(|record| matches!(record.efforts, Support::Unverified(_))));
    assert_eq!(CATALOG_SOURCE.schema, "agy-models-text-v1");
    assert_eq!(CATALOG_SOURCE.arguments, ["models"]);
    let duplicate = SHORT_CATALOG.replace("gemini-helium-low\tGemini", "gemini-helium-high\tGemini");
    assert_eq!(parse_catalog(duplicate.as_bytes()).err(), Some(ContractError::AmbiguousModel));
    for bad in [
        "Fetching available models...\n".to_owned(),
        String::new(),
        format!("{SHORT_CATALOG}Error: AGY_POOL_SATURATED: pool\n"),
        SHORT_CATALOG.replace('\t', " "),
        SHORT_CATALOG.replace("\tGemini Helium (Low)", "\t"),
        SHORT_CATALOG.replace("gemini-helium-low", "gemini helium low"),
    ] {
        assert!(parse_catalog(bad.as_bytes()).is_err(), "{bad:?}");
    }
}

// ---------------------------------------------------------------- probes through the user's PATH entry

struct Lab { sandbox: support::Sandbox, image: PathBuf, launcher: PathBuf }
fn write_executable(path: &Path, bytes: &[u8]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}
fn rustc(source: &str, output: &Path) {
    std::fs::create_dir_all(output.parent().unwrap()).unwrap();
    let file = output.with_extension("rs");
    std::fs::write(&file, source).unwrap();
    assert!(std::process::Command::new("rustc").arg(&file).arg("-o").arg(output).status().unwrap().success());
}
/// A native image named `antigravity` that answers `--version` slowly enough to be observed.
fn lab() -> Lab {
    let sandbox = support::Sandbox::new();
    let image = sandbox.parent.join("Caskroom/antigravity-cli/1.5.22/antigravity");
    rustc(r#"fn main() { std::thread::sleep(std::time::Duration::from_millis(400)); println!("1.5.22"); }"#, &image);
    let launcher = sandbox.parent.join("pool/launcher");
    Lab { sandbox, image, launcher }
}
fn bounds() -> ReadBounds { ReadBounds { deadline: Duration::from_secs(10), max_output_bytes: 65536 } }
/// `agy` that execs the image in place (a package wrapper).
fn exec_route(lab: &Lab) -> PathBuf {
    let bin = lab.sandbox.parent.join("package/bin");
    write_executable(&bin.join("agy"), format!("#!/bin/sh\nexec '{}' \"$@\"\n", lab.image.display()).as_bytes());
    bin
}
/// `agy` that execs a native pool launcher, which starts the image as its child (a user wrapper).
fn child_route(lab: &Lab) -> PathBuf {
    let launcher = lab.launcher.clone();
    rustc(&format!(r#"fn main() {{
        let status = std::process::Command::new({:?}).args(std::env::args().skip(1)).status().unwrap();
        std::process::exit(status.code().unwrap_or(1));
    }}"#, lab.image), &launcher);
    let bin = lab.sandbox.parent.join("user wrappers");
    write_executable(&bin.join("agy"), format!("#!/bin/sh\nexec '{}' \"$@\"\n", launcher.display()).as_bytes());
    bin
}
fn path_of(first: &Path) -> std::ffi::OsString { std::env::join_paths([first, Path::new("/usr/bin"), Path::new("/bin")]).unwrap() }

#[test]
fn runtime_probe_fences_the_image_the_entry_becomes_and_requires_antigravity_behind_it() {
    let lab = lab();
    // The pane process ends as whatever the entry execs into: the image itself, or a pool
    // launcher whose child is `antigravity`. That image is the fence; antigravity proves identity.
    for (bin, fence) in [(exec_route(&lab), lab.image.clone()), (child_route(&lab), lab.launcher.clone())] {
        let engine = fence.canonicalize().unwrap();
        let command = PublicCommand::resolve("agy", &path_of(&bin)).unwrap();
        assert_eq!(command.entry, bin.join("agy"), "the PATH entry as found is the launcher");
        assert_eq!(probe_launcher(&command, &mut RealCommandRunner::default(), bounds()).unwrap().version, "1.5.22");
        let runtime = probe_runtime(&command, &lab.sandbox.parent, &mut RealCommandRunner::default(), bounds()).unwrap();
        assert_eq!(runtime.engine, engine, "{}", bin.display());
        assert_eq!(runtime.native.executable_sha256, digest(&std::fs::read(&engine).unwrap()), "the fence hash is the fence image's");
        assert_eq!((runtime.native.version.as_str(), runtime.native.harness.as_str(), runtime.native.ui.as_str()), ("1.5.22", "agy", "tui"));
        assert_eq!(runtime.launcher().executable, bin.join("agy"));
        assert_eq!(runtime.launcher().command, "agy");
    }
}

#[test]
fn runtime_probe_refuses_when_no_antigravity_image_runs_behind_the_entry() {
    let lab = lab();
    let other = lab.sandbox.parent.join("other/not-the-engine");
    rustc(r#"fn main() { println!("1.5.22"); }"#, &other);
    let bin = lab.sandbox.parent.join("impostor/bin");
    write_executable(&bin.join("agy"), format!("#!/bin/sh\nexec '{}' \"$@\"\n", other.display()).as_bytes());
    let command = PublicCommand::resolve("agy", &path_of(&bin)).unwrap();
    let error = probe_runtime(&command, &lab.sandbox.parent, &mut RealCommandRunner::default(), bounds()).err().expect("no engine, no runtime").to_string();
    assert!(error.contains("Antigravity native image not observed behind its PATH entry"), "{error}");
}

// ---------------------------------------------------------------- plan and owned files

fn setup_with(lab: &Lab, bin: &Path, mcp: McpStdio) -> (AgyAdapter, LaunchRequest, CatalogObservation) {
    let command = PublicCommand::resolve("agy", &path_of(bin)).unwrap();
    let metadata = probe_launcher(&command, &mut RealCommandRunner::default(), bounds()).unwrap();
    let mut runtime = probe_runtime(&command, &lab.sandbox.parent, &mut RealCommandRunner::default(), bounds()).unwrap();
    runtime.native.platform = Platform::MacOs;
    let observed = CatalogObservation { provider: ProviderId::new(ID).unwrap(), native: metadata, schema: CATALOG_SOURCE.schema.into(),
        models: parse_catalog(SHORT_CATALOG.as_bytes()).unwrap() };
    let catalog = runtime.bind_catalog(&observed).unwrap();
    let project = lab.sandbox.parent.join("actual-project");
    std::fs::create_dir_all(project.join(".git")).unwrap();
    std::fs::create_dir_all(&lab.sandbox.root).unwrap();
    let a = AgyAdapter::new(mcp).unwrap().with_runtime(runtime.clone()).with_project(project.clone()).unwrap();
    let mut r = support::request(&lab.sandbox.root, "worker");
    r.provider = ID.into(); r.native = runtime.native.clone(); r.input_profile = Some(PROFILES[0].id.into());
    r.paths.cwd = resolve_cwd(&project).unwrap(); r.paths.launcher = runtime.launcher(); r.paths.executable = runtime.engine.clone();
    r.paths.candidate = "/fake/candidate".into(); r.model = Some("gemini-helium-low".into());
    r.prompt = Some("# Team Agent instruction layer: Role\nROLE-MARKER\n\nTEAM".into()); r.bypass = true;
    (a, r, catalog)
}
fn setup(lab: &Lab, bin: &Path) -> (AgyAdapter, LaunchRequest, CatalogObservation) { setup_with(lab, bin, mcp()) }
fn plan(a: &AgyAdapter, r: &LaunchRequest, catalog: &CatalogObservation) -> Result<(ResolvedLaunch, LaunchPlan), ContractError> {
    let resolved = resolve_launch(&AGY_DESCRIPTOR, &a.hooks(), r, Some(catalog))?;
    let plan = a.plan(&resolved)?;
    validate_launch_plan(&AGY_DESCRIPTOR, &resolved, &plan)?;
    Ok((resolved, plan))
}
fn launch(lab: &Lab, bin: &Path, tweak: impl Fn(&mut LaunchRequest)) -> (LaunchRequest, LaunchPlan) {
    let (a, mut r, catalog) = setup(lab, bin);
    tweak(&mut r);
    let (_, plan) = plan(&a, &r, &catalog).unwrap();
    (r, plan)
}
fn strings(plan: &LaunchPlan) -> Vec<String> { plan.arguments.iter().map(|arg| arg.to_str().unwrap().to_owned()).collect() }
fn folder(r: &LaunchRequest) -> PathBuf { PathBuf::from("agy").join(agent_name(&r.identity)) }
fn settings(plan: &LaunchPlan) -> serde_json::Value { serde_json::from_str(&strings(plan)[5]).unwrap() }
fn resource<'a>(plan: &'a LaunchPlan, name: &str) -> &'a OwnedResourceRequest {
    plan.materialization.iter().find(|m| m.path.relative().file_name().unwrap() == name).unwrap_or_else(|| panic!("{name}"))
}

#[test]
fn plan_runs_bare_agy_in_the_project_with_the_owned_agent_folder_settings_model_and_bypass() {
    let lab = lab();
    let bin = child_route(&lab);
    let (r, plan) = launch(&lab, &bin, |_| {});
    let seat_dir = r.paths.runtime_root.join(folder(&r));
    assert_eq!(plan.launcher.command, "agy");
    assert_eq!(plan.launcher.executable, bin.join("agy"));
    assert_eq!(plan.executable, lab.launcher.canonicalize().unwrap(), "the fence is the pool launcher the pane process becomes");
    assert_eq!(plan.cwd, r.paths.cwd.path);
    let args = strings(&plan);
    assert_eq!(args[0], "--add-dir");
    assert_eq!(args[1], seat_dir.to_str().unwrap());
    assert_eq!(args[2], "--agent");
    assert_eq!(args[3], agent_name(&r.identity));
    assert_eq!(args[4], "--settings");
    assert!(!args[5].contains('\n'), "one compact argv element");
    let settings = settings(&plan);
    assert_eq!(settings["trustedWorkspaces"], serde_json::json!([r.paths.cwd.path.to_str().unwrap(), seat_dir.to_str().unwrap()]));
    assert_eq!(settings["statusLine"]["type"], "command");
    assert!(settings["statusLine"]["command"].is_string());
    assert_eq!(&args[6..8], ["--model", "gemini-helium-low"]);
    assert!(matches!(&plan.carriers.model, CarrierUse::Specified(CarrierRef::Arguments(indices)) if indices.contains(&7)), "{:?}", plan.carriers.model);
    assert_eq!(args.iter().filter(|arg| *arg == "--dangerously-skip-permissions").count(), 1);
    for forbidden in ["-p", "--print", "-i", "--prompt-interactive", "-c", "--continue", "-r", "--resume", "--mode", "--effort", "--sandbox",
        "--remote-agent", "--remote-control", "--project", "--new-project", "--log-file", "mcp", "plugin"] {
        assert!(!args.iter().any(|arg| arg == forbidden), "{forbidden} in {args:?}");
    }
    assert!(!args.iter().any(|arg| arg.starts_with("--conversation")), "fresh launches name no conversation");
    assert!(!args.iter().any(|arg| arg.contains("ROLE-MARKER")), "the role never rides argv");
    assert_eq!(plan.environment.remove, BTreeSet::from(["AGY_ADC_AUTH".to_owned(), "GEMINI_API_KEY".to_owned(), "GOOGLE_API_KEY".to_owned()]));
    for key in ["HOME", "XDG_CONFIG_HOME", "PATH"] { assert!(!plan.environment.set.contains_key(key), "{key}"); }
    assert_eq!(plan.expected_session, ExpectedSession::CaptureAfterLaunch);
    let script = String::from_utf8(team_agent_contract::host::shell::launch_script(&plan, &Default::default()).unwrap()).unwrap();
    assert!(script.contains("\nexec 'agy' '--add-dir' "), "{script}");
    for forbidden in ["antigravity", "Caskroom", "pool/launcher", "/opt/homebrew"] { assert!(!script.contains(forbidden), "{forbidden} in {script}"); }
    let (_, bare) = launch(&lab, &bin, |r| r.bypass = false);
    assert!(!strings(&bare).iter().any(|arg| arg == "--dangerously-skip-permissions"));
    assert!(std::fs::read_dir(&r.paths.cwd.path).unwrap().all(|entry| entry.unwrap().file_name() == ".git"), "planning writes nothing in the project");
}

#[test]
fn effort_is_ignored_with_its_reason_and_never_carried() {
    let lab = lab();
    let (a, mut r, catalog) = setup(&lab, &exec_route(&lab));
    for effort in ["low", "medium", "high", "xhigh", "max", "ultra"] {
        r.role_effort = Some(effort.into());
        let (resolved, plan) = plan(&a, &r, &catalog).unwrap();
        match resolved.effort() {
            EffortResolution::Ignored { reason, .. } => assert_eq!(reason.code, "agy-effort-in-model-id"),
            other => panic!("{effort}: {other:?}"),
        }
        assert!(!strings(&plan).iter().any(|arg| arg.contains("effort")), "{effort}");
    }
    r.role_effort = None; r.team_effort = Some("high".into());
    let (resolved, _) = plan(&a, &r, &catalog).unwrap();
    assert!(!matches!(resolved.effort(), EffortResolution::Pass(_)), "the team default is never inherited");
}

#[test]
fn three_owned_files_under_one_generation_folder_carry_the_role_the_plugin_and_the_server() {
    let lab = lab();
    let (r, plan) = launch(&lab, &exec_route(&lab), |_| {});
    let agent = agent_name(&r.identity);
    let base = folder(&r);
    assert_eq!(plan.materialization.len(), 3, "{:?}", plan.materialization.iter().map(|m| m.path.relative()).collect::<Vec<_>>());
    assert!(plan.materialization.iter().all(|m| m.path.root() == r.paths.runtime_root.as_path() && m.owner == r.identity && m.path.relative().starts_with(&base)));
    let agent_file = resource(&plan, &format!("{agent}.md"));
    assert_eq!(agent_file.kind, ResourceKind::AgentConfig);
    assert_eq!(agent_file.path.relative(), base.join(".agents/agents").join(format!("{agent}.md")));
    let (manifest, server) = (resource(&plan, "plugin.json"), resource(&plan, "mcp_config.json"));
    assert_eq!((manifest.kind, server.kind), (ResourceKind::McpConfig, ResourceKind::McpConfig));
    let plugin = manifest.path.relative().parent().unwrap().file_name().unwrap().to_str().unwrap().to_owned();
    assert_eq!(manifest.path.relative(), base.join(&plugin).join("plugin.json"));
    assert_eq!(server.path.relative(), base.join(&plugin).join("mcp_config.json"));
    // The agent file: YAML front matter, then the whole role and team prompt as its body.
    let text = String::from_utf8(agent_file.contents.clone()).unwrap();
    let (front, body) = text.strip_prefix("---\n").and_then(|rest| rest.split_once("\n---\n")).expect("closed front matter");
    // Without `tools` an agy custom agent can only read; a teammate must write files and run commands.
    for line in [format!("name: {agent}"), "description: Team Agent owned teammate".into(), format!("plugins: [../../{plugin}]"),
        "tools: [read_file, edit_file, write_file, run_command, manage_task, search_web]".into()] {
        assert!(front.lines().any(|l| l == line), "{line} not in {front}");
    }
    let srv = server_name(&r.identity);
    let note = format!("Team messages use only the MCP server {plugin}_{srv}: call its send_message tool (arguments to and content). A built-in send_message that takes a conversation ID as its recipient is not the team tool; never use it for team messages. Only if this turn's tools give you no way to call that MCP server, use run_command in the workspace to run team-agent send <recipient> --stdin with the message on standard input. Never use the CLI after attempting the MCP call for that message, even on failure or uncertainty.");
    assert_eq!(body, format!("{note}\n\n{}", r.prompt.as_deref().unwrap()));
    assert_eq!(serde_json::from_slice::<serde_json::Value>(&manifest.contents).unwrap(), serde_json::json!({ "name": plugin }));
    let servers: serde_json::Value = serde_json::from_slice(&server.contents).unwrap();
    assert_eq!(servers.as_object().unwrap().len(), 1);
    assert_eq!(servers["mcpServers"].as_object().unwrap().len(), 1);
    assert_eq!(servers["mcpServers"][srv.as_str()], serde_json::json!({
        "command": "/fake/candidate", "args": ["contract-mcp", "a b/中文"], "env": { "OWNED_VALUE": "quoted \"text\"" } }));
    assert_eq!(plan.carriers.prompt, CarrierUse::Specified(CarrierRef::Resource(agent_file.path.clone())));
    assert_eq!(plan.carriers.mcp, CarrierUse::Specified(CarrierRef::Resource(server.path.clone())));
    // Without environment the server entry omits `env`.
    let (a, r, catalog) = setup_with(&lab, &exec_route(&lab), McpStdio { executable: "/fake/candidate".into(), arguments: vec![], environment: BTreeMap::new() });
    let (_, quiet) = self::plan(&a, &r, &catalog).unwrap();
    let servers: serde_json::Value = serde_json::from_slice(&resource(&quiet, "mcp_config.json").contents).unwrap();
    assert!(servers["mcpServers"][srv.as_str()].get("env").is_none(), "{servers}");
}

#[test]
fn tool_names_are_stable_per_seat_while_the_agent_folder_is_per_generation() {
    let first = identity();
    let mut next = first.clone(); next.generation = Generation(2); next.instance = InstanceId::new("instance-2").unwrap();
    let mut peer = first.clone(); peer.seat = SeatId::new("peer").unwrap();
    assert_eq!(server_name(&first), server_name(&next), "resume keeps <plugin>_<server>/<tool> names");
    assert_ne!(server_name(&first), server_name(&peer));
    assert_ne!(agent_name(&first), agent_name(&next));
    assert_ne!(agent_name(&first), agent_name(&peer));
    let agent = agent_name(&first);
    assert!(agent.len() == 21 && agent.starts_with("team-") && agent[5..].chars().all(|c| c.is_ascii_hexdigit()), "{agent}");
}

#[test]
fn the_owned_status_line_command_prints_the_seat_row_from_agys_payload() {
    let lab = lab();
    let (r, plan) = launch(&lab, &exec_route(&lab), |_| {});
    let command = settings(&plan)["statusLine"]["command"].as_str().unwrap().to_owned();
    assert!(!command.trim_start().starts_with('/') && command.contains("sed"), "PATH-resolved sed, no absolute program: {command}");
    let run = |payload: &str| {
        use std::io::Write;
        let mut child = std::process::Command::new("/bin/sh").arg("-c").arg(&command).env_clear().env("PATH", "/usr/bin:/bin")
            .stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).spawn().unwrap();
        child.stdin.take().unwrap().write_all(payload.as_bytes()).unwrap();
        String::from_utf8(child.wait_with_output().unwrap().stdout).unwrap()
    };
    let row = |id: &str| format!("team-agent-seat {} session={id}", server_name(&r.identity));
    // Compact single-line payloads as agy 1.5.22 writes them.
    let before = r#"{"cwd":"/p","session_id":"","conversation_id":"","transcript_path":"/t","model":{"id":"Gemini Helium (Low)","display_name":"Gemini Helium (Low)","effort":"low"},"version":"1.5.22","agent_state":"idle"}"#;
    let after = before.replace(r#""conversation_id":"""#, &format!(r#""conversation_id":"{SID}""#));
    assert_eq!(run(before).trim_end(), row(""));
    assert_eq!(run(&after).trim_end(), row(SID));
    assert_eq!(run(&after).lines().count(), 1);
    assert_eq!(run(&format!("{after}\n")).trim_end(), row(SID));
}

#[test]
fn resume_adds_the_exact_conversation_and_keeps_every_other_carrier() {
    let lab = lab();
    let (a, r, catalog) = setup(&lab, &exec_route(&lab));
    let binding = ResumeBinding { provider: ProviderId::new(ID).unwrap(), native_session: NativeSessionId::new(SID).unwrap(), storage: SessionStorage::Local,
        cwd: r.paths.cwd.clone(), native: r.native.clone(), source: r.identity.clone(), origin: CaptureOrigin::CurrentNativeSession,
        evidence_kind: r.evidence_kind, evidence_sha256: digest(b"status row"), backing: None };
    let mut resume = r.clone();
    resume.operation = Operation::Resume; resume.identity.generation = Generation(2);
    resume.resume = Some(ResumeRequest { binding, expected_source: r.identity.clone() });
    let (resolved, plan) = plan(&a, &resume, &catalog).unwrap();
    assert!(matches!(resolved.expected_session(), ExpectedSession::Resume(_)));
    let args = strings(&plan);
    assert_eq!(args.iter().filter(|arg| **arg == format!("--conversation={SID}")).count(), 1, "{args:?}");
    assert!(!args.iter().any(|arg| ["-c", "--continue", "-r", "--resume"].contains(&arg.as_str())));
    assert_eq!(args[1], resume.paths.runtime_root.join(folder(&resume)).to_str().unwrap());
    assert_eq!(args[3], agent_name(&resume.identity));
    assert_eq!(plan.materialization.len(), 3);
}

#[test]
fn a_model_missing_from_this_reading_api_auth_or_a_foreign_candidate_is_refused_before_any_effect() {
    let lab = lab();
    let (a, r, catalog) = setup(&lab, &exec_route(&lab));
    for model in [Some("gemini-4-carbon-low"), Some("Gemini Helium (Low)"), None] {
        let mut wrong = r.clone(); wrong.model = model.map(Into::into);
        assert!(plan(&a, &wrong, &catalog).is_err(), "{model:?} is not in this account's reading");
    }
    for auth in [AuthMode::OfficialApi, AuthMode::CompatibleApi] {
        let mut api = r.clone(); api.auth = auth;
        assert!(plan(&a, &api, &catalog).is_err(), "{auth:?}");
    }
    let mut wrong = r.clone(); wrong.paths.candidate = "/another/candidate".into();
    assert!(plan(&a, &wrong, &catalog).is_err(), "MCP candidate");
    let mut wrong = r.clone(); wrong.provider = "grok_build".into();
    assert!(plan(&a, &wrong, &catalog).is_err(), "provider");
    assert!(std::fs::read_dir(&lab.sandbox.root).unwrap().next().is_none(), "nothing written");
}

// ---------------------------------------------------------------- screen surfaces

#[test]
fn ruled_composer_reads_ready_busy_paste_and_unknown() {
    assert_eq!(surface(&ready()), InputSurface::ComposerReady);
    assert_eq!(surface(&screen("> Reply with exactly PONG.\n  PONG", None, ">", &status_row(SID))), InputSurface::ComposerReady);
    let signed = screen("⚠ Sign-in update needed\n  ⎿  Your sign-in is missing permissions that are now required. Run /logout to sign in again.", None, PLACEHOLDER, &status_row(""));
    assert_eq!(surface(&signed), InputSurface::ComposerReady, "the sign-in notice is history only");
    assert_eq!(surface(&screen("", None, &format!("> {HEADER}\n  line two"), &status_row(""))), InputSurface::ComposerContainsPaste);
    for busy in ["✻  Generating...", "❆  Working...", "✢  Thinking... 12s", "✻  Running command... 18s"] {
        assert_eq!(surface(&screen("> task", Some(busy), ">", &status_row(SID))), InputSurface::Busy, "{busy}");
    }
    let quoted = screen("> why does it say\n✻  Generating...\n  because the model was working", None, ">", &status_row(SID));
    assert_eq!(surface(&quoted), InputSurface::ComposerReady, "a spinner row in history is not the row above the rule");
    assert_eq!(surface("$ agy\nzsh: command not found: agy\n"), InputSurface::ShellOrUnknown);
    assert_eq!(surface(&format!("{}\n> \n", rule())), InputSurface::ShellOrUnknown, "one rule is not a composer");
}

#[test]
fn startup_risk_screens_are_refused_by_predicate_and_never_answered() {
    let not_found = screen("⚠ Agent Not Found\n  ⎿  unknown agent \"team-0123456789abcdef\" (available: core). Using the default agent instead.", None, PLACEHOLDER, &status_row(""));
    let model = screen("⚠ Warning\n  ⎿  model gemini-4-carbon-low is not recognized as a known model or custom model in settings. Using \"Gemini Helium (High)\" instead.", None, PLACEHOLDER, &status_row(""));
    let trust = screen("Accessing workspace:\n\n/owned/cwd\n\nDo you trust the contents of this project?\n\nAntigravity CLI requires permission to read, edit, and execute files here.\n\n> Yes, I trust this folder\n  No, exit\n\n  ↑/↓ Navigate · enter Confirm", None, ">", &status_row(""));
    for (text, predicate) in [(not_found, "agy-owned-agent-not-found"), (model, "agy-model-not-applied"), (trust, "agy-trust-modal-unexpected")] {
        assert_eq!(surface(&text), InputSurface::StartupRiskWarning, "{predicate}");
        let observed = adapter().interpret(&frame(text, None, 1));
        assert_eq!(observed.surface, InputSurface::StartupRiskWarning);
        assert_eq!(observed.predicate.as_deref(), Some(predicate));
    }
    let lone = screen("⚠ Warning\n  ⎿  something else entirely", None, PLACEHOLDER, &status_row(""));
    assert_eq!(surface(&lone), InputSurface::ComposerReady, "only the model sentence makes a warning a risk");
}

#[test]
fn folded_and_inline_pastes_latch_only_this_attempt() {
    let capsule = screen("", None, "> [Pasted text #1 +81 lines]", &status_row(""));
    match adapter().interpret(&frame(capsule.clone(), Some(StepKind::Paste), 81)).paste_latch {
        PasteLatch::Seen { native_identity } => assert!(native_identity.starts_with("agy-owned-folded-v1:"), "{native_identity}"),
        other => panic!("{other:?}"),
    }
    let wrong_count = frame(screen("", None, "> [Pasted text #1 +80 lines]", &status_row("")), Some(StepKind::Paste), 81);
    assert!(!matches!(adapter().interpret(&wrong_count).paste_latch, PasteLatch::Seen { .. }));
    assert!(!matches!(adapter().interpret(&frame(capsule.clone(), None, 81)).paste_latch, PasteLatch::Seen { .. }), "no paste step yet");
    let mut stale = frame(capsule, Some(StepKind::Paste), 81);
    stale.baseline = Some(CaptureBaseline { scope: scope(1), text: stale.text.clone() });
    assert!(!matches!(adapter().interpret(&stale).paste_latch, PasteLatch::Seen { .. }), "a capsule already on screen before the paste is not ours");
    let inline = frame(screen("", None, &format!("> {HEADER}\n  line two\n  line three"), &status_row("")), Some(StepKind::Paste), 7);
    assert!(matches!(adapter().interpret(&inline).paste_latch, PasteLatch::Seen { .. }));
    let other = frame(screen("", None, "> somebody else's draft", &status_row("")), Some(StepKind::Paste), 7);
    assert!(!matches!(adapter().interpret(&other).paste_latch, PasteLatch::Seen { .. }));
}

#[test]
fn acceptance_needs_a_new_history_entry_for_this_message_not_an_empty_composer() {
    let pasted = frame(screen("", None, "> [Pasted text #1 +81 lines]", &status_row("")), Some(StepKind::Paste), 81);
    let latch = adapter().interpret(&pasted).paste_latch;
    assert!(matches!(latch, PasteLatch::Seen { .. }));
    let submitted = |text: String| { let mut f = frame(text, Some(StepKind::InitialSubmit), 81); f.paste_latch = latch.clone(); f.scope = scope(3); f };
    let accepted = submitted(screen(&format!("> {HEADER}\n  line two"), Some("✻  Generating..."), ">", &status_row("")));
    assert_eq!(adapter().interpret(&accepted).surface, InputSurface::NativeAccepted);
    let empty_busy = submitted(screen("", Some("✻  Generating..."), ">", &status_row("")));
    assert_ne!(adapter().interpret(&empty_busy).surface, InputSurface::NativeAccepted, "busy and empty prove nothing");
    let still_there = submitted(screen(&format!("> {HEADER}\n  line two"), None, "> [Pasted text #1 +81 lines]", &status_row("")));
    assert_ne!(adapter().interpret(&still_there).surface, InputSurface::NativeAccepted, "the composer must be empty");
    let older = screen(&format!("> {HEADER}\n  older turn"), None, ">", &status_row(""));
    let mut repaint = submitted(older.clone());
    repaint.baseline = Some(CaptureBaseline { scope: scope(1), text: older });
    assert_ne!(adapter().interpret(&repaint).surface, InputSurface::NativeAccepted, "an entry already in the baseline is not this message");
}

#[test]
fn semantic_reader_maps_only_busy_and_ready() {
    let read = |text: &str| adapter().read(&NativeRecord { scope: scope(1), kind: NativeRecordKind::Surface, bytes: text.as_bytes().to_vec() }).outcome;
    assert_eq!(read(&screen("> task", Some("✻  Generating..."), ">", &status_row(SID))), ProbeOutcome::Observed(SemanticEvidence::Busy));
    assert_eq!(read(&ready()), ProbeOutcome::Observed(SemanticEvidence::Idle));
    assert!(matches!(read("plain"), ProbeOutcome::Unknown(_)));
}

// ---------------------------------------------------------------- session binding

#[test]
fn session_comes_only_from_the_owned_status_row_below_the_composer() {
    let srv = server_name(&identity());
    let bound = screen("> task", None, ">", &status_row(SID));
    assert_eq!(session_id(&bound, &srv).unwrap().as_str(), SID);
    assert!(matches!(session_id(&ready(), &srv), Err(PENDING_NATIVE_SESSION)), "no conversation before the first message");
    // Not drawn yet (first startup frames, or the last row under the rule is not ours): deferred.
    let quoted = screen(&status_row(SID), None, ">", "Gemini Helium·h·1%");
    for early in ["".to_owned(), "                Antigravity CLI 1.5.22\n".to_owned(), quoted] {
        assert!(matches!(session_id(&early, &srv), Err(PENDING_NATIVE_SESSION)), "{early}");
    }
    let foreign = screen("> task", None, ">", &format!("team-agent-seat team-other session={SID}"));
    let doubled = format!("{bound}{}\n", status_row(SID));
    for bad in [foreign, doubled] {
        let error = session_id(&bad, &srv).unwrap_err();
        assert!(format!("{error:?}").contains("agy session status row"), "{error:?}: {bad}");
    }
    for bad in [screen("> task", None, ">", &status_row(&SID.to_uppercase())), screen("> task", None, ">", &status_row("latest"))] {
        let result = session_id(&bad, &srv);
        assert!(result.is_err() && !matches!(result, Err(PENDING_NATIVE_SESSION)), "{bad}");
    }
}

#[test]
fn bind_accepts_only_the_current_native_session_of_this_seat() {
    let text = screen("> task", None, ">", &status_row(SID));
    let binding = adapter().bind(&evidence(text.clone())).unwrap();
    assert_eq!(binding.native_session.as_str(), SID);
    assert_eq!(binding.storage, SessionStorage::Local);
    assert_eq!(binding.origin, CaptureOrigin::CurrentNativeSession);
    assert!(binding.backing.is_none());
    assert!(matches!(adapter().bind(&evidence(ready())), Err(PENDING_NATIVE_SESSION)), "deferred, never invented");
    assert!(matches!(adapter().bind(&evidence(String::new())), Err(PENDING_NATIVE_SESSION)), "a blank startup frame is not a refusal");
    let mut resumed = evidence(text.clone()); resumed.origin = CaptureOrigin::ExplicitResumeLaunch;
    assert!(adapter().bind(&resumed).is_err());
    let mut harness = evidence(text.clone()); harness.native.harness = "grok-build".into();
    assert!(adapter().bind(&harness).is_err());
    let mut other_seat = evidence(text); other_seat.scope.identity.seat = SeatId::new("peer").unwrap();
    assert!(adapter().bind(&other_seat).is_err(), "the row names another seat's server");
}
