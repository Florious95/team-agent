//! Developer-owned public contract tests. The fixture provider is not Kiro or a native adapter.
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::PathBuf;
use std::time::Duration;

use team_agent_contract::contract::delivery::*;
use team_agent_contract::contract::descriptor::*;
use team_agent_contract::contract::fork::*;
use team_agent_contract::contract::hooks::*;
use team_agent_contract::contract::plan::*;
use team_agent_contract::contract::probe::*;
use team_agent_contract::contract::session::*;
use team_agent_contract::contract::types::*;

const NO: Reason = Reason {
    code: "fixture-not-supported",
    message: "Not supported by this test fixture",
};
const HASH: Digest = Digest([1; 32]);
const POLICY_HASH: Digest = Digest([2; 32]);
const CANDIDATE_HASH: Digest = Digest([3; 32]);
static CONFIRMATIONS: [ConfirmationStep; 1] = [ConfirmationStep {
    predicate: "current-confirmation",
    key: PhysicalKey::Enter,
    deadline: Duration::from_millis(100),
}];
static QUEUE_ACTIONS: [QueueAction; 1] = [QueueAction {
    predicate: "current-queue",
    key: PhysicalKey::Enter,
    max_presses: 8,
    interval: Duration::from_millis(10),
}];
static PROFILES: [InputProfile; 1] = [InputProfile {
    id: "fixture-tui",
    identity: ProfileIdentity::Exact {
        version: "1.0",
        executable_sha256: HASH,
    },
    harness: "fixture-engine",
    ui: "fixture-ui",
    platform: Platform::Linux,
    policy_sha256: POLICY_HASH,
    operations: &[
        Operation::FirstBusiness,
        Operation::OrdinarySend,
        Operation::InWindowBranch,
    ],
    channel: Channel::Tmux,
    policy: Support::Supported(SubmitPolicy {
        paste_mode: PasteMode::Bracketed,
        payload_trailer: PayloadTrailer::None,
        initial_submit: PhysicalKey::Enter,
        confirmation_steps: &[],
        retry_budget: RetryBudget::Never,
        queue_flush: &[],
        timing: InputTiming {
            capture_interval: Duration::from_millis(10),
            stable_window: Duration::from_millis(20),
            paste_to_submit_floor: Duration::from_millis(30),
            deadline: Duration::from_secs(1),
        },
        max_submit_keys: 1,
    }),
}];

fn descriptor() -> ProviderDescriptor {
    ProviderDescriptor {
        identity: IdentityFacet {
            id: "fixture",
            display_name: "Contract fixture",
            binary: "fixture-cli",
            aliases: &["fixture-alias"],
            leader: Support::Unsupported(NO),
        },
        model: ModelFacet {
            selection: Support::Supported(ModelSelection::ExactCatalogId),
            omitted: OmittedModel::Reject,
            catalog: Support::Supported(CatalogSource {
                arguments: &["models", "--json"],
                schema: "fixture-models-v1",
            }),
        },
        effort: EffortFacet {
            admission: [
                EffortAdmission::Pass,
                EffortAdmission::Pass,
                EffortAdmission::Pass,
                EffortAdmission::Pass,
                EffortAdmission::Reject(NO),
                EffortAdmission::Reject(NO),
            ],
            carrier: Support::Supported(ValueCarrier::Flag("--effort")),
            inherit_team_default: false,
            model_dependent: true,
        },
        auth: AuthFacet {
            subscription: Support::Supported(AuthMechanism::NativeExistingSession),
            official_api: Support::Unsupported(NO),
            compatible_api: Support::Unverified(NO),
        },
        bypass: BypassFacet {
            intent: Support::Supported(BypassPolicy {
                enabled_arguments: &["--trust"],
                requires_startup_consent: true,
            }),
        },
        prompt: PromptFacet {
            carrier: Support::Supported(PromptCarrier::Argv),
        },
        mcp: McpFacet {
            carrier: Support::Supported(McpCarrier::Argv),
            scope: ResourceScope::RuntimeRoot,
            tools: &TEAM_TOOLS,
            isolation: McpIsolation::AmbientExcluded,
        },
        tool_names: ToolNameFacet {
            naming: Support::Supported(ToolNaming::StaticServer { key: "owned-team" }),
        },
        session: SessionFacet {
            fresh: FreshSession::CaptureAfterLaunch,
            resume: Support::Supported(ResumeMode::ExactId),
        },
        fork: ForkFacet {
            in_window: Support::Supported(()),
            full_snapshot: Support::Unsupported(NO),
            native_new_seat: Support::Unverified(NO),
            allowed_auth: &[AuthMode::NativeSubscription],
        },
        input: InputFacet {
            busy_submit: BusySubmit::SingleEnter,
            profiles: Support::Supported(&PROFILES),
        },
        startup: StartupFacet {
            interactive: true,
            authorized_consent: Support::Supported(()),
        },
        probe_sources: ProbeSourcesFacet {
            process: Support::Supported(ProbeSource::Host),
            pane: Support::Supported(ProbeSource::NativeSurface),
            server: Support::Supported(ProbeSource::ServerLifecycle),
            client_binding: Support::Supported(ProbeSource::NativeRuntime),
            round_trip: Support::Supported(ProbeSource::NativeRuntime),
            semantic: Support::Unsupported(NO),
        },
        workspace: WorkspaceFacet {
            config_scope: ResourceScope::RuntimeRoot,
            shared_cwd: false,
            requires_materialization_lease: false,
        },
        teardown: TeardownFacet {
            resources: &[
                ResourcePolicy {
                    kind: ResourceKind::Prompt,
                    disposition: ResourceDisposition::OwnedRemovable,
                },
                ResourcePolicy {
                    kind: ResourceKind::SessionBacking,
                    disposition: ResourceDisposition::OwnedPreserved,
                },
                ResourcePolicy {
                    kind: ResourceKind::NativeDatabase,
                    disposition: ResourceDisposition::Forbidden,
                },
            ],
        },
    }
}

struct Fixture;
static FIXTURE: Fixture = Fixture;
impl CatalogHook for Fixture {
    fn discover(
        &self,
        _: &CatalogRequest,
        _: &mut dyn BoundedReadHost,
    ) -> Result<CatalogObservation, ReadFailure> {
        Err(ReadFailure::Unknown(NO))
    }
}
impl PlanHook for Fixture {
    fn plan(&self, resolved: &ResolvedLaunch) -> Result<LaunchPlan, ContractError> {
        let request = resolved.request();
        let mut arguments: Vec<OsString> = vec!["chat".into()];
        let model = if let Some(model) = resolved.model() {
            let index = arguments.len();
            arguments.push("--model".into());
            arguments.push(model.into());
            CarrierUse::Specified(CarrierRef::Arguments(vec![index, index + 1]))
        } else {
            CarrierUse::NotRequested
        };
        let prompt = if let Some(prompt) = &request.prompt {
            let index = arguments.len();
            arguments.push("--prompt".into());
            arguments.push(prompt.into());
            CarrierUse::Specified(CarrierRef::Arguments(vec![index, index + 1]))
        } else {
            CarrierUse::NotRequested
        };
        let mcp = if request.mode == LaunchMode::FullWorker {
            let index = arguments.len();
            arguments.push("--mcp".into());
            arguments.push("owned-team".into());
            CarrierUse::Specified(CarrierRef::Arguments(vec![index, index + 1]))
        } else {
            CarrierUse::NotRequested
        };
        let bypass = if request.bypass {
            let index = arguments.len();
            arguments.push("--trust".into());
            CarrierUse::Specified(CarrierRef::Arguments(vec![index]))
        } else {
            CarrierUse::NotRequested
        };
        let effort = match resolved.effort() {
            EffortResolution::Unspecified => CarrierUse::NotRequested,
            EffortResolution::Ignored { reason, .. } => CarrierUse::NotCarried(*reason),
            EffortResolution::Pass(effort) => {
                let index = arguments.len();
                arguments.push("--effort".into());
                arguments.push(effort.as_str().into());
                CarrierUse::Specified(CarrierRef::Arguments(vec![index, index + 1]))
            }
        };
        match resolved.expected_session() {
            ExpectedSession::SnapshotTarget { backing, .. } => {
                arguments.push("--resume-path".into());
                arguments.push(backing.path().into_os_string());
            }
            ExpectedSession::CaptureAfterNativeFork { parent } => {
                arguments.push("--fork-parent".into());
                arguments.push(parent.as_str().into());
            }
            _ => {}
        }
        Ok(LaunchPlan {
            launcher: request.paths.launcher.clone(),
            executable_inputs: vec![],
            executable: request.paths.executable.clone(),
            arguments,
            cwd: request.paths.cwd.path.clone(),
            environment: EnvironmentDelta {
                remove: BTreeSet::new(),
                set: BTreeMap::new(),
            },
            expected_session: resolved.expected_session().clone(),
            materialization: vec![],
            carriers: CarrierReport {
                model,
                prompt,
                mcp,
                bypass,
                effort,
            },
        })
    }
}
impl MaterializeHook for Fixture {
    fn materialize(
        &self,
        _: &[OwnedResourceRequest],
        _: &mut dyn OwnedIo,
    ) -> Result<MaterializeReceipt, PartialFailure> {
        Err(PartialFailure {
            error: ContractError::Unsupported {
                field: "fixture I/O",
                reason: NO,
            },
            receipt: MaterializeReceipt { resources: vec![] },
        })
    }
}
impl SessionHook for Fixture {
    fn bind(&self, _: &ScopedSessionEvidence) -> Result<ResumeBinding, ContractError> {
        Err(ContractError::Unverified {
            field: "fixture capture",
            reason: NO,
        })
    }
}
impl SemanticReader for Fixture {
    fn read(&self, record: &NativeRecord) -> Probe<SemanticEvidence> {
        Probe {
            scope: record.scope.clone(),
            outcome: if record.bytes == b"busy" {
                ProbeOutcome::Observed(SemanticEvidence::Busy)
            } else {
                ProbeOutcome::Unknown(NO)
            },
        }
    }
}
impl InteractionHook for Fixture {
    fn interpret(&self, frame: &CaptureFrame) -> InteractionObservation {
        InteractionObservation {
            scope: frame.scope.clone(),
            surface: if frame.text == "fixture-composer" {
                InputSurface::ComposerReady
            } else {
                InputSurface::ShellOrUnknown
            },
            predicate: None,
            current_message: frame.message.clone(),
            current_attempt: frame.attempt.clone(),
            paste_latch: frame.paste_latch.clone(),
            control_paste: None,
        }
    }
}
impl ForkHook for Fixture {
    fn stage(
        &self,
        _: &ResolvedFork,
        _: &mut dyn OwnedIo,
    ) -> Result<NativeForkPlan, PartialFailure> {
        Err(PartialFailure {
            error: ContractError::Unsupported {
                field: "fixture staging",
                reason: NO,
            },
            receipt: MaterializeReceipt { resources: vec![] },
        })
    }
}
fn hooks() -> ProviderHooks<'static> {
    ProviderHooks {
        catalog: HookBinding::Bound(&FIXTURE),
        plan: HookBinding::Bound(&FIXTURE),
        materialize: HookBinding::Bound(&FIXTURE),
        session: HookBinding::Bound(&FIXTURE),
        semantic: HookBinding::NotRequired(NO),
        interaction: HookBinding::Bound(&FIXTURE),
        fork: HookBinding::Bound(&FIXTURE),
    }
}
fn identity() -> InstanceIdentity {
    InstanceIdentity {
        scope: ScopeId::new("scope-one").unwrap(),
        seat: SeatId::new("worker-one").unwrap(),
        instance: InstanceId::new("instance-one").unwrap(),
        generation: Generation(1),
    }
}
fn native() -> NativeIdentity {
    NativeIdentity {
        version: "1.0".into(),
        harness: "fixture-engine".into(),
        ui: "fixture-ui".into(),
        platform: Platform::Linux,
        executable_sha256: HASH,
    }
}
fn request() -> LaunchRequest {
    LaunchRequest {
        provider: "fixture".into(),
        operation: Operation::Fresh,
        mode: LaunchMode::FullWorker,
        auth: AuthMode::NativeSubscription,
        model: Some("native/vendor/model-X".into()),
        role_effort: Some("high".into()),
        team_effort: Some("max".into()),
        bypass: true,
        prompt: Some("quoted \"role\"\n你好".into()),
        identity: identity(),
        native: native(),
        paths: LaunchPaths {
            launcher: LaunchEntrypoint {
                command: "fixture-cli".into(),
                search_path: "/opt/fixture user bin:/usr/bin".into(),
                executable: "/opt/fixture user bin/fixture-cli".into(),
                sha256: HASH,
            },
            executable: "/Applications/Fixture CLI.app/bin/fixture".into(),
            candidate: "/tmp/contract candidate/bin".into(),
            cwd: CwdIdentity {
                path: "/tmp/工作 'one'".into(),
                identity: HASH,
            },
            runtime_root: "/tmp/owned root".into(),
        },
        channel: Channel::Tmux,
        input_profile: Some("fixture-tui".into()),
        evidence_kind: EvidenceKind::Fixture,
        preassigned_session: None,
        resume: None,
        fork: None,
    }
}
fn catalog() -> CatalogObservation {
    CatalogObservation {
        provider: ProviderId::new("fixture").unwrap(),
        native: native(),
        schema: "fixture-models-v1".into(),
        models: vec![ModelRecord {
            id: "native/vendor/model-X".into(),
            efforts: Support::Supported(vec![Effort::Medium, Effort::High]),
        }],
    }
}
fn resolved() -> ResolvedLaunch {
    resolve_launch(&descriptor(), &hooks(), &request(), Some(&catalog())).unwrap()
}
fn policy() -> SubmitPolicy {
    PROFILES[0].policy.require("fixture").unwrap().clone()
}
fn binding() -> ResumeBinding {
    let request = request();
    ResumeBinding {
        provider: ProviderId::new("fixture").unwrap(),
        native_session: NativeSessionId::new("native:session/one").unwrap(),
        storage: SessionStorage::Local,
        cwd: request.paths.cwd,
        native: request.native,
        source: request.identity,
        origin: CaptureOrigin::CurrentNativeSession,
        evidence_kind: EvidenceKind::Fixture,
        evidence_sha256: HASH,
        backing: None,
    }
}
fn capability() -> CapabilityEvidence {
    CapabilityEvidence {
        provider: ProviderId::new("fixture").unwrap(),
        native: native(),
        profile_id: "fixture-tui".into(),
        policy_sha256: POLICY_HASH,
        candidate_sha256: CANDIDATE_HASH,
        evidence_sha256: HASH,
        kind: EvidenceKind::Fixture,
        operation: Operation::OrdinarySend,
        channel: Channel::Tmux,
    }
}

#[test]
fn exact_provider_lookup_has_no_default_or_implicit_alias() {
    let d = descriptor();
    let registry = [&d];
    assert_eq!(
        resolve_provider(&registry, "grok", NameMode::CanonicalOnly),
        Err(ContractError::UnknownProvider)
    );
    assert!(resolve_provider(&registry, "fixture-alias", NameMode::CanonicalOnly).is_err());
    assert_eq!(
        resolve_provider(&registry, "fixture-alias", NameMode::ExplicitAliases)
            .unwrap()
            .identity
            .id,
        "fixture"
    );
    assert_eq!(
        resolve_provider(&[&d, &d], "fixture", NameMode::CanonicalOnly),
        Err(ContractError::AmbiguousProvider)
    );
}

#[test]
fn required_hooks_are_operation_specific_and_never_empty_success() {
    let mut h = hooks();
    h.plan = HookBinding::NotRequired(NO);
    assert_eq!(
        validate_descriptor(&descriptor(), &h, Operation::Fresh),
        Err(ContractError::MissingHook("H2 PlanHook"))
    );
    assert!(validate_descriptor(&descriptor(), &h, Operation::Catalog).is_ok());
    h = hooks();
    h.catalog = HookBinding::Unverified(NO);
    assert!(matches!(
        validate_descriptor(&descriptor(), &h, Operation::Fresh),
        Err(ContractError::Unverified { .. })
    ));
    h = hooks();
    h.session = HookBinding::NotRequired(NO);
    assert!(validate_descriptor(&descriptor(), &h, Operation::Fresh).is_err());
    h = hooks();
    h.interaction = HookBinding::NotRequired(NO);
    assert!(validate_descriptor(&descriptor(), &h, Operation::OrdinarySend).is_err());
    let mut d = descriptor();
    d.prompt.carrier = Support::Supported(PromptCarrier::ScopedFile);
    h = hooks();
    h.materialize = HookBinding::NotRequired(NO);
    assert!(validate_descriptor(&d, &h, Operation::Fresh).is_err());
    d = descriptor();
    d.probe_sources.semantic = Support::Supported(ProbeSource::SessionRecords);
    assert!(validate_descriptor(&d, &hooks(), Operation::Fresh).is_err());
}

#[test]
fn exact_native_model_is_preserved_without_vendor_stripping_or_case_folding() {
    let value = resolved();
    assert_eq!(value.model(), Some("native/vendor/model-X"));
    for wrong in [
        "model-X",
        "native/vendor/model-x",
        " native/vendor/model-X",
        "",
        "   ",
    ] {
        let mut r = request();
        r.model = Some(wrong.into());
        assert!(resolve_launch(&descriptor(), &hooks(), &r, Some(&catalog())).is_err());
    }
    let mut r = request();
    r.provider = "kiro".into();
    assert!(matches!(
        resolve_launch(&descriptor(), &hooks(), &r, Some(&catalog())),
        Err(ContractError::UnknownProvider)
    ));
}

#[test]
fn catalog_is_bound_to_native_identity_and_schema_and_cannot_be_ambiguous() {
    let mut c = catalog();
    c.native.harness = "another-engine".into();
    assert!(resolve_launch(&descriptor(), &hooks(), &request(), Some(&c)).is_err());
    c = catalog();
    c.schema = "unknown-schema".into();
    assert!(resolve_launch(&descriptor(), &hooks(), &request(), Some(&c)).is_err());
    c = catalog();
    c.models.push(c.models[0].clone());
    assert!(matches!(
        resolve_launch(&descriptor(), &hooks(), &request(), Some(&c)),
        Err(ContractError::AmbiguousModel)
    ));
    assert!(resolve_launch(&descriptor(), &hooks(), &request(), None).is_err());
}

#[test]
fn effort_grammar_is_finite_and_does_not_downgrade() {
    assert_eq!(Effort::parse(" high "), Ok(Effort::High));
    for invalid in ["HIGH", "x-high", "", "auto", "extreme"] {
        assert_eq!(Effort::parse(invalid), Err(ContractError::UnknownEffort));
    }
    let mut r = request();
    r.role_effort = Some("max".into());
    assert!(matches!(
        resolve_launch(&descriptor(), &hooks(), &r, Some(&catalog())),
        Err(ContractError::EffortRejected(_))
    ));
    r.role_effort = Some("low".into());
    assert!(matches!(
        resolve_launch(&descriptor(), &hooks(), &r, Some(&catalog())),
        Err(ContractError::EffortNotAvailableForModel)
    ));
}

#[test]
fn team_effort_is_not_inherited_without_policy_and_role_wins() {
    let mut r = request();
    r.role_effort = None;
    assert_eq!(
        resolve_launch(&descriptor(), &hooks(), &r, Some(&catalog()))
            .unwrap()
            .effort(),
        &EffortResolution::Unspecified
    );
    let mut d = descriptor();
    d.effort.inherit_team_default = true;
    assert!(resolve_launch(&d, &hooks(), &r, Some(&catalog())).is_err());
    r.role_effort = Some("medium".into());
    assert_eq!(
        resolve_launch(&d, &hooks(), &r, Some(&catalog()))
            .unwrap()
            .effort(),
        &EffortResolution::Pass(Effort::Medium)
    );
}

#[test]
fn ignored_effort_requires_an_explicit_carrier_report() {
    let mut d = descriptor();
    d.effort.admission[Effort::High.index()] = EffortAdmission::IgnoreWithReason(NO);
    let value = resolve_launch(&d, &hooks(), &request(), Some(&catalog())).unwrap();
    let mut plan = FIXTURE.plan(&value).unwrap();
    assert!(validate_launch_plan(&d, &value, &plan).is_ok());
    plan.carriers.effort = CarrierUse::NotRequested;
    assert!(validate_launch_plan(&d, &value, &plan).is_err());
}

#[test]
fn worker_launch_rejects_unsupported_auth_missing_prompt_unverified_profile_and_wrong_channel() {
    let mut r = request();
    r.auth = AuthMode::OfficialApi;
    assert!(matches!(
        resolve_launch(&descriptor(), &hooks(), &r, Some(&catalog())),
        Err(ContractError::Unsupported { .. })
    ));
    r = request();
    r.prompt = None;
    assert!(resolve_launch(&descriptor(), &hooks(), &r, Some(&catalog())).is_err());
    r = request();
    r.channel = Channel::Acp;
    assert!(resolve_launch(&descriptor(), &hooks(), &r, Some(&catalog())).is_err());
    let mut d = descriptor();
    d.input.profiles = Support::Unverified(NO);
    assert!(matches!(
        resolve_launch(&d, &hooks(), &request(), Some(&catalog())),
        Err(ContractError::Unverified { .. })
    ));
}

#[test]
fn worker_launch_rejects_ambient_mcp_and_global_mutation() {
    let mut d = descriptor();
    d.mcp.isolation = McpIsolation::Unverified;
    assert!(resolve_launch(&d, &hooks(), &request(), Some(&catalog())).is_err());
    d = descriptor();
    d.workspace.config_scope = ResourceScope::Global;
    assert!(resolve_launch(&d, &hooks(), &request(), Some(&catalog())).is_err());
    d = descriptor();
    d.workspace.config_scope = ResourceScope::WorkingDirectory;
    d.workspace.shared_cwd = true;
    assert!(validate_descriptor(&d, &hooks(), Operation::Fresh).is_err());
    d.workspace.requires_materialization_lease = true;
    assert!(validate_descriptor(&d, &hooks(), Operation::Fresh).is_ok());
}

#[test]
fn plans_are_deterministic_and_keep_argv_boundaries() {
    let value = resolved();
    let plan = FIXTURE.plan(&value).unwrap();
    assert!(plan == FIXTURE.plan(&value).unwrap());
    assert!(validate_launch_plan(&descriptor(), &value, &plan).is_ok());
    assert_eq!(plan.executable, request().paths.executable);
    assert_eq!(plan.launcher, request().paths.launcher);
    assert_eq!(plan.cwd, request().paths.cwd.path);
    assert!(plan
        .arguments
        .contains(&OsString::from("quoted \"role\"\n你好")));
    assert!(plan
        .arguments
        .contains(&OsString::from("native/vendor/model-X")));
    // The fixture plan alone proves nothing about the product. The owned pane's launch
    // script must hand every plan argument to the public command as exactly one argv
    // element, byte for byte: replay its exec line through sh and read argv back.
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let script = team_agent_contract::host::shell::launch_script(&plan, &BTreeSet::new())
            .expect("launch script for a valid plan");
        // The exec statement is the script's last statement; a quoted argument may span lines.
        let at = script
            .windows(b"\nexec ".len())
            .rposition(|window| window == b"\nexec ")
            .expect("launch script ends with one exec statement");
        let exec = &script[at + b"\nexec ".len()..];
        let replay = [
            b"argv_of() { shift; printf '%s\\000' \"$@\"; }; argv_of ".as_slice(),
            exec,
        ]
        .concat();
        let output = std::process::Command::new("sh")
            .arg("-c")
            .arg(std::ffi::OsStr::from_bytes(&replay))
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .output()
            .expect("run sh");
        assert!(output.status.success(), "replaying the exec line failed: {output:?}");
        let mut argv: Vec<&[u8]> = output.stdout.split(|byte| *byte == 0).collect();
        assert_eq!(argv.pop(), Some(&b""[..]), "argv replay ends with a NUL");
        let expected: Vec<&[u8]> = plan.arguments.iter().map(|arg| arg.as_encoded_bytes()).collect();
        assert_eq!(
            argv, expected,
            "the launch script must keep every plan argument as one argv element, byte for byte"
        );
    }
}

#[test]
fn every_plan_execs_the_framework_resolved_public_command_by_bare_name() {
    let value = resolved();
    let original = FIXTURE.plan(&value).unwrap();
    // A provider cannot swap the command, its PATH route or the entry it fences.
    for change in 0..5 {
        let mut p = original.clone();
        match change {
            0 => p.launcher.command = "fixture-cli-native".into(),
            1 => p.launcher.executable = "/Applications/Fixture CLI.app/bin/fixture-cli".into(),
            2 => p.launcher.search_path = "/usr/bin".into(),
            3 => {
                p.environment.set.insert("PATH".into(), "/elsewhere".into());
            }
            _ => {
                p.environment.remove.insert("PATH".into());
            }
        }
        assert!(validate_launch_plan(&descriptor(), &value, &p).is_err(), "{change}");
    }
    // The request itself must name the descriptor's public binary on its PATH.
    for (command, executable) in [
        ("fixture", "/opt/fixture user bin/fixture"),
        ("/opt/x/fixture-cli", "/opt/x/fixture-cli"),
        ("fixture-cli", "/elsewhere/fixture-cli"),
    ] {
        let mut r = request();
        r.paths.launcher.command = command.into();
        r.paths.launcher.executable = executable.into();
        assert!(resolve_launch(&descriptor(), &hooks(), &r, Some(&catalog())).is_err(), "{command}");
    }
    let mut r = request();
    r.paths.launcher.search_path = "relative/bin:/opt/fixture user bin".into();
    assert!(resolve_launch(&descriptor(), &hooks(), &r, Some(&catalog())).is_err());
}

#[test]
fn missing_or_dangling_carriers_and_changed_effort_value_are_rejected() {
    let value = resolved();
    let original = FIXTURE.plan(&value).unwrap();
    let mut p = original.clone();
    p.carriers.mcp = CarrierUse::NotCarried(NO);
    assert!(validate_launch_plan(&descriptor(), &value, &p).is_err());
    p = original.clone();
    p.carriers.prompt = CarrierUse::Specified(CarrierRef::Arguments(vec![usize::MAX]));
    assert!(validate_launch_plan(&descriptor(), &value, &p).is_err());
    p = original.clone();
    p.carriers.effort = CarrierUse::Specified(CarrierRef::Arguments(vec![1, 2]));
    assert!(validate_launch_plan(&descriptor(), &value, &p).is_err());
    p = original;
    *p.arguments.last_mut().unwrap() = "medium".into();
    assert!(validate_launch_plan(&descriptor(), &value, &p).is_err());
}

#[test]
fn environment_unset_precedes_overlay_without_reading_process_environment() {
    let delta = EnvironmentDelta {
        remove: BTreeSet::from(["OLD".into(), "CURRENT".into()]),
        set: BTreeMap::from([("CURRENT".into(), OsString::from("new"))]),
    };
    let base = BTreeMap::from([
        ("OLD".into(), OsString::from("old")),
        ("CURRENT".into(), OsString::from("stale")),
        ("KEEP".into(), OsString::from("same")),
    ]);
    let result = delta.apply(&base).unwrap();
    assert!(!result.contains_key("OLD"));
    assert_eq!(result["CURRENT"], "new");
    assert_eq!(result["KEEP"], "same");
    assert_eq!(base["CURRENT"], "stale");
    let bad = EnvironmentDelta {
        remove: BTreeSet::new(),
        set: BTreeMap::from([("BAD=KEY".into(), "value".into())]),
    };
    assert!(bad.validate().is_err());
}

#[test]
fn ownership_paths_and_resource_classification_fail_closed() {
    for relative in ["", "/absolute", "../escape", "a/../../escape"] {
        assert!(OwnedPath::new("/tmp/owned".into(), relative.into()).is_err());
    }
    assert!(OwnedPath::new("relative".into(), "prompt".into()).is_err());
    let value = resolved();
    let mut p = FIXTURE.plan(&value).unwrap();
    p.materialization.push(OwnedResourceRequest {
        path: OwnedPath::new("/another-root".into(), "prompt".into()).unwrap(),
        owner: identity(),
        kind: ResourceKind::Prompt,
        contents: vec![],
    });
    assert!(validate_launch_plan(&descriptor(), &value, &p).is_err());
    p.materialization[0].path =
        OwnedPath::new(request().paths.runtime_root, "prompt".into()).unwrap();
    assert!(validate_launch_plan(&descriptor(), &value, &p).is_ok());
    p.materialization[0].kind = ResourceKind::NativeDatabase;
    assert!(validate_launch_plan(&descriptor(), &value, &p).is_err());
}

#[test]
fn submit_budgets_separate_confirmation_retry_wrap_and_queue() {
    let mut p = policy();
    assert_eq!(p.key_upper_bound(), Ok(1));
    p.confirmation_steps = &CONFIRMATIONS;
    p.max_submit_keys = 2;
    assert_eq!(p.key_upper_bound(), Ok(2));
    assert!(p.validate().is_ok());
    p.retry_budget = RetryBudget::Guarded {
        predicate: "proven-no-effect",
        additional: 2,
        wrap_gap: 1,
    };
    assert!(p.validate().is_err());
    p.confirmation_steps = &[];
    p.queue_flush = &QUEUE_ACTIONS;
    p.max_submit_keys = 12;
    assert_eq!(p.key_upper_bound(), Ok(12));
    assert!(p.validate().is_ok());
    p.max_submit_keys = 11;
    assert!(p.validate().is_err());
}

#[test]
fn invalid_timing_missing_guards_overflow_and_newline_submit_are_rejected() {
    let mut p = policy();
    p.timing.capture_interval = Duration::ZERO;
    assert!(p.validate().is_err());
    p = policy();
    p.retry_budget = RetryBudget::Guarded {
        predicate: "",
        additional: 1,
        wrap_gap: 0,
    };
    assert!(p.validate().is_err());
    p = policy();
    p.retry_budget = RetryBudget::Guarded {
        predicate: "no-effect",
        additional: u16::MAX,
        wrap_gap: 0,
    };
    assert_eq!(p.key_upper_bound(), Err(ContractError::BudgetOverflow));
    p = policy();
    p.initial_submit = PhysicalKey::LineFeed;
    assert!(p.validate().is_err());
    p = policy();
    p.initial_submit = PhysicalKey::CtrlJ;
    assert!(p.validate().is_err());
    p = policy();
    p.payload_trailer = PayloadTrailer::VerifiedBytes {
        bytes: b"\n",
        evidence: "",
    };
    assert!(p.validate().is_err());
}

#[test]
fn submit_policy_resolution_requires_the_exact_profile_and_evidence_scope() {
    let d = descriptor();
    let h = hooks();
    let n = native();
    let e = capability();
    let mut r = PolicyRequest {
        provider: "fixture",
        native: &n,
        profile_id: "fixture-tui",
        operation: Operation::OrdinarySend,
        channel: Channel::Tmux,
        evidence: &e,
        required_evidence_kind: EvidenceKind::Fixture,
        candidate_sha256: CANDIDATE_HASH,
    };
    assert_eq!(
        resolve_submit_policy(&d, &h, &r)
            .unwrap()
            .policy()
            .key_upper_bound(),
        Ok(1)
    );
    r.required_evidence_kind = EvidenceKind::Native;
    assert!(resolve_submit_policy(&d, &h, &r).is_err());
    r.required_evidence_kind = EvidenceKind::Fixture;
    r.candidate_sha256 = HASH;
    assert!(resolve_submit_policy(&d, &h, &r).is_ok());
    r.candidate_sha256 = CANDIDATE_HASH;
    r.channel = Channel::Acp;
    assert!(resolve_submit_policy(&d, &h, &r).is_err());
    r.channel = Channel::Tmux;
    r.operation = Operation::FirstBusiness;
    assert!(resolve_submit_policy(&d, &h, &r).is_err());
}

#[test]
fn fresh_and_resume_requests_cannot_silently_substitute_each_other() {
    let mut r = request();
    r.operation = Operation::Resume;
    assert!(resolve_launch(&descriptor(), &hooks(), &r, Some(&catalog())).is_err());
    r.resume = Some(ResumeRequest {
        binding: binding(),
        expected_source: identity(),
    });
    assert!(resolve_launch(&descriptor(), &hooks(), &r, Some(&catalog())).is_err());
    r.identity.generation = Generation(2);
    let value = resolve_launch(&descriptor(), &hooks(), &r, Some(&catalog())).unwrap();
    let mut p = FIXTURE.plan(&value).unwrap();
    assert!(validate_launch_plan(&descriptor(), &value, &p).is_ok());
    p.expected_session = ExpectedSession::CaptureAfterLaunch;
    assert!(validate_launch_plan(&descriptor(), &value, &p).is_err());
    r.operation = Operation::Fresh;
    assert!(resolve_launch(&descriptor(), &hooks(), &r, Some(&catalog())).is_err());
}

#[test]
fn resume_rejects_other_harness_owner_cwd_cloud_and_missing_exact_path() {
    let b = binding();
    let provider = ProviderId::new("fixture").unwrap();
    let source = identity();
    let n = native();
    let cwd = request().paths.cwd;
    let mut expected = ResumeExpectation {
        provider: &provider,
        source: &source,
        cwd: &cwd,
        native: &n,
        evidence_kind: EvidenceKind::Fixture,
        mode: ResumeMode::ExactId,
    };
    assert!(validate_resume(&b, &expected).is_ok());
    let mut bad = b.clone();
    bad.native.harness = "other-engine".into();
    assert!(validate_resume(&bad, &expected).is_err());
    bad = b.clone();
    bad.source.generation = Generation(99);
    assert!(validate_resume(&bad, &expected).is_err());
    bad = b.clone();
    bad.cwd.identity = POLICY_HASH;
    assert!(validate_resume(&bad, &expected).is_err());
    bad = b.clone();
    bad.storage = SessionStorage::Cloud;
    assert!(validate_resume(&bad, &expected).is_err());
    expected.mode = ResumeMode::ExactPath;
    assert!(validate_resume(&b, &expected).is_err());
}

fn fork_request(mode: ForkMode) -> ForkRequest {
    ForkRequest {
        mode,
        auth: AuthMode::NativeSubscription,
        source: binding(),
        expected_source: identity(),
        target: identity(),
        target_native_session: None,
        target_backing: None,
        channel: Channel::Tmux,
        input_profile: Some("fixture-tui".into()),
        cwd: request().paths.cwd,
        native: native(),
        evidence_kind: EvidenceKind::Fixture,
        selected_turn: Some(1),
        operation_id: OperationId::new("fork-one").unwrap(),
    }
}

#[test]
fn fork_families_require_distinct_admission_and_target_identity() {
    assert!(resolve_fork(
        &descriptor(),
        &hooks(),
        &fork_request(ForkMode::InWindowBranch)
    )
    .is_ok());
    assert!(matches!(
        resolve_fork(
            &descriptor(),
            &hooks(),
            &fork_request(ForkMode::NewSeatFullSnapshot)
        ),
        Err(ContractError::Unsupported { .. })
    ));
    assert!(matches!(
        resolve_fork(
            &descriptor(),
            &hooks(),
            &fork_request(ForkMode::NativeNewSeat)
        ),
        Err(ContractError::Unverified { .. })
    ));
    let mut r = fork_request(ForkMode::InWindowBranch);
    r.target.seat = SeatId::new("other-seat").unwrap();
    assert!(resolve_fork(&descriptor(), &hooks(), &r).is_err());
    let mut h = hooks();
    h.fork = HookBinding::NotRequired(NO);
    assert!(matches!(
        resolve_fork(&descriptor(), &h, &fork_request(ForkMode::InWindowBranch)),
        Err(ContractError::MissingHook("H7 ForkHook"))
    ));
}

#[test]
fn effect_floor_never_decreases_after_observation_or_persistence_failure() {
    let all = [
        DeliveryEffect::NoEffect,
        DeliveryEffect::MayHavePasted,
        DeliveryEffect::PastedUnsubmitted,
        DeliveryEffect::MayHaveSubmitted,
        DeliveryEffect::Submitted,
    ];
    for before in all {
        for later in all {
            assert!(before.retain_floor(later) >= before);
        }
    }
    assert_eq!(
        DeliveryEffect::MayHaveSubmitted.retain_floor(DeliveryEffect::NoEffect),
        DeliveryEffect::MayHaveSubmitted
    );
}

fn scope() -> EvidenceScope {
    EvidenceScope {
        identity: identity(),
        endpoint: "/tmp/owned.sock".into(),
        pane: "%1".into(),
        binding: "binding-one".into(),
        session: None,
        sequence: 10,
        observed_at: Duration::from_millis(100),
        valid_for: Duration::from_millis(50),
        source: "fixture-owned-observation".into(),
    }
}
fn process_identity() -> ProcessIdentity {
    ProcessIdentity {
        pid: 123,
        birth_identity: "birth-one".into(),
        executable: PathBuf::from("/fixture/bin"),
        executable_sha256: HASH,
    }
}
fn expected<'a>(
    owner: &'a InstanceIdentity,
    process: &'a ProcessIdentity,
) -> EvidenceExpectation<'a> {
    EvidenceExpectation {
        identity: owner,
        endpoint: "/tmp/owned.sock",
        pane: "%1",
        binding: "binding-one",
        session: None,
        minimum_sequence: 10,
        now: Duration::from_millis(120),
        process,
        profile_id: "fixture-tui",
        server_key: "owned-team",
    }
}
fn process_probe() -> Probe<ProcessAliveEvidence> {
    Probe {
        scope: scope(),
        outcome: ProbeOutcome::Observed(ProcessAliveEvidence {
            process: process_identity(),
        }),
    }
}
fn pane_probe() -> Probe<PaneReadyEvidence> {
    Probe {
        scope: scope(),
        outcome: ProbeOutcome::Observed(PaneReadyEvidence {
            profile_id: "fixture-tui".into(),
            surface: InputSurface::ComposerReady,
        }),
    }
}
fn binding_probe() -> Probe<ClientBindingEvidence> {
    Probe {
        scope: scope(),
        outcome: ProbeOutcome::Observed(ClientBindingEvidence {
            server_key: "owned-team".into(),
            tools: TEAM_TOOLS.to_vec(),
            source: ClientBindingSource::NativeRegistry,
        }),
    }
}

#[test]
fn per_tool_roundtrip_admits_worker_results_without_claiming_a_whole_registry() {
    let owner = identity();
    let process = process_identity();
    let e = expected(&owner, &process);
    let mut binding = binding_probe();
    for (source, tools, ready) in [
        (ClientBindingSource::NativeToolRoundtrip, vec![LogicalTool::ReportResult], true),
        (ClientBindingSource::NativeToolRoundtrip, vec![LogicalTool::SendMessage], false),
        (ClientBindingSource::NativeToolRoundtrip, vec![LogicalTool::GetTeamStatus], false),
        (ClientBindingSource::NativeToolRoundtrip, vec![], false),
        (ClientBindingSource::NativeToolRoundtrip, vec![LogicalTool::ReportResult; 2], false),
        (ClientBindingSource::NativeRegistry, vec![LogicalTool::ReportResult], false),
        (ClientBindingSource::NativeClientDiscovery, vec![LogicalTool::ReportResult], false),
    ] {
        binding.outcome = ProbeOutcome::Observed(ClientBindingEvidence {
            server_key: e.server_key.into(), tools: tools.clone(), source,
        });
        let outcome = evaluate_send_gate(&process_probe(), &pane_probe(), &binding, &e,
            Operation::OrdinarySend, BootstrapAllowance::Disabled);
        assert_eq!(matches!(outcome, SendGate::ReadyForInput { consume_bootstrap: false }), ready);
        assert!(matches!(&binding.outcome, ProbeOutcome::Observed(evidence) if evidence.tools == tools));
    }
    binding.outcome = ProbeOutcome::Observed(ClientBindingEvidence {
        server_key: e.server_key.into(), tools: vec![LogicalTool::ReportResult],
        source: ClientBindingSource::NativeToolRoundtrip,
    });
    binding.scope.identity.generation = Generation(99);
    assert!(matches!(evaluate_send_gate(&process_probe(), &pane_probe(), &binding, &e,
        Operation::OrdinarySend, BootstrapAllowance::Disabled), SendGate::Blocked(_)));
}

#[test]
fn first_input_needs_current_composer_but_not_its_own_t3c_reply() {
    let owner = identity();
    let process = process_identity();
    let e = expected(&owner, &process);
    assert_eq!(
        evaluate_send_gate(
            &process_probe(),
            &pane_probe(),
            &binding_probe(),
            &e,
            Operation::FirstBusiness,
            BootstrapAllowance::Disabled
        ),
        SendGate::ReadyForInput {
            consume_bootstrap: false
        }
    );
    let mut pane = pane_probe();
    pane.outcome = ProbeOutcome::Observed(PaneReadyEvidence {
        profile_id: "fixture-tui".into(),
        surface: InputSurface::ShellOrUnknown,
    });
    assert!(matches!(
        evaluate_send_gate(
            &process_probe(),
            &pane,
            &binding_probe(),
            &e,
            Operation::FirstBusiness,
            BootstrapAllowance::Disabled
        ),
        SendGate::Blocked(_)
    ));
}

#[test]
fn unknown_capture_is_not_permission_to_send_keys_but_a_busy_composer_is_admitted() {
    let owner = identity();
    let process = process_identity();
    let e = expected(&owner, &process);
    let mut pane = pane_probe();
    pane.outcome = ProbeOutcome::Error {
        code: "capture-failed".into(),
    };
    assert!(matches!(
        evaluate_send_gate(
            &process_probe(),
            &pane,
            &binding_probe(),
            &e,
            Operation::OrdinarySend,
            BootstrapAllowance::Disabled
        ),
        SendGate::Blocked(_)
    ));
    // Busy is never a gate: a busy or queued composer takes business input like a ready one.
    for surface in [InputSurface::Busy, InputSurface::Queued] {
        pane.outcome = ProbeOutcome::Observed(PaneReadyEvidence {
            profile_id: "fixture-tui".into(),
            surface,
        });
        assert!(matches!(
            evaluate_send_gate(
                &process_probe(),
                &pane,
                &binding_probe(),
                &e,
                Operation::OrdinarySend,
                BootstrapAllowance::Disabled
            ),
            SendGate::ReadyForInput { consume_bootstrap: false }
        ));
    }
}

#[test]
fn bootstrap_is_explicit_single_use_and_never_bypasses_unknown_surface() {
    let owner = identity();
    let process = process_identity();
    let e = expected(&owner, &process);
    let binding = Probe {
        scope: scope(),
        outcome: ProbeOutcome::Unknown(NO),
    };
    let allowance = BootstrapAllowance::AuthorizedFirstBusinessOnce { remaining: 1 };
    assert_eq!(
        evaluate_send_gate(
            &process_probe(),
            &pane_probe(),
            &binding,
            &e,
            Operation::FirstBusiness,
            allowance
        ),
        SendGate::ReadyForInput {
            consume_bootstrap: true
        }
    );
    for op in [Operation::FirstBusiness, Operation::OrdinarySend] {
        assert!(matches!(
            evaluate_send_gate(
                &process_probe(),
                &pane_probe(),
                &binding,
                &e,
                op,
                BootstrapAllowance::Disabled
            ),
            SendGate::Blocked(_)
        ));
    }
    for remaining in [0, 2] {
        assert!(matches!(
            evaluate_send_gate(
                &process_probe(),
                &pane_probe(),
                &binding,
                &e,
                Operation::FirstBusiness,
                BootstrapAllowance::AuthorizedFirstBusinessOnce { remaining }
            ),
            SendGate::Blocked(_)
        ));
    }
    let pane = Probe {
        scope: scope(),
        outcome: ProbeOutcome::Unknown(NO),
    };
    assert!(matches!(
        evaluate_send_gate(
            &process_probe(),
            &pane,
            &binding,
            &e,
            Operation::FirstBusiness,
            allowance
        ),
        SendGate::Blocked(_)
    ));
}

#[test]
fn stale_generation_endpoint_sequence_time_and_pid_cannot_reuse_ready() {
    let owner = identity();
    let process = process_identity();
    let e = expected(&owner, &process);
    let mut variants = Vec::new();
    let mut s = scope();
    s.identity.generation = Generation(0);
    variants.push(s);
    s = scope();
    s.endpoint = "/wrong.sock".into();
    variants.push(s);
    s = scope();
    s.sequence = 9;
    variants.push(s);
    s = scope();
    s.observed_at = Duration::from_millis(1);
    variants.push(s);
    s = scope();
    s.observed_at = Duration::from_millis(121);
    variants.push(s);
    for scope in variants {
        let pane = Probe {
            scope,
            outcome: pane_probe().outcome,
        };
        assert!(matches!(
            evaluate_send_gate(
                &process_probe(),
                &pane,
                &binding_probe(),
                &e,
                Operation::OrdinarySend,
                BootstrapAllowance::Disabled
            ),
            SendGate::Blocked(_)
        ));
    }
    let mut p = process_identity();
    p.birth_identity = "reused-pid".into();
    let p = Probe {
        scope: scope(),
        outcome: ProbeOutcome::Observed(ProcessAliveEvidence { process: p }),
    };
    assert!(matches!(
        evaluate_send_gate(
            &p,
            &pane_probe(),
            &binding_probe(),
            &e,
            Operation::OrdinarySend,
            BootstrapAllowance::Disabled
        ),
        SendGate::Blocked(_)
    ));
}

#[test]
fn independent_protocol_facts_are_preserved_when_process_probe_fails() {
    // An Unknown process probe blocks input, and only the process layer is reported: the
    // current pane and binding facts are neither discarded nor turned into failures.
    // (A round-trip probe is never a gate input, so comparing one with its own clone, as
    // this case used to, could not fail.)
    let p = Probe {
        scope: scope(),
        outcome: ProbeOutcome::Unknown(NO),
    };
    let owner = identity();
    let process = process_identity();
    let e = expected(&owner, &process);
    let gate = evaluate_send_gate(
        &p,
        &pane_probe(),
        &binding_probe(),
        &e,
        Operation::OrdinarySend,
        BootstrapAllowance::Disabled,
    );
    assert_eq!(
        gate,
        SendGate::Blocked(vec![GateIssue {
            layer: ProbeLayer::Process,
            failure: GateFailure::Unknown,
        }]),
        "an Unknown process probe must block with exactly one Process issue; the independent pane and binding facts stay valid"
    );
}

#[test]
fn host_send_attributes_missing_handshake_to_server_even_when_client_is_bound() {
    use team_agent_contract::runtime::probes::{evaluate_protocol_gate, ProtocolRequirement, ProtocolSnapshot};
    let owner = identity();
    let process = process_identity();
    let snap = ProtocolSnapshot { server: Probe { scope: scope(), outcome: ProbeOutcome::Unknown(NO) },
        binding: binding_probe(), calls: vec![] };
    assert_eq!(evaluate_protocol_gate(&process_probe(), &pane_probe(), &snap, &expected(&owner, &process),
        Operation::OrdinarySend, ProtocolRequirement::HostSend, BootstrapAllowance::Disabled),
        SendGate::Blocked(vec![GateIssue { layer: ProbeLayer::Server, failure: GateFailure::Unknown }]));
}

fn new_seat_fork(mode: ForkMode) -> ForkRequest {
    let mut r = fork_request(mode);
    r.target.seat = SeatId::new("child-seat").unwrap();
    r.target.instance = InstanceId::new("child-instance").unwrap();
    r.selected_turn = None;
    if mode == ForkMode::NewSeatFullSnapshot {
        r.source.backing = Some("/tmp/source/session.jsonl".into());
        r.target_native_session = Some(NativeSessionId::new("native-child").unwrap());
        r.target_backing = Some(
            OwnedPath::new(request().paths.runtime_root, "child/session.jsonl".into()).unwrap(),
        );
    }
    r
}

fn fork_descriptor() -> ProviderDescriptor {
    let mut d = descriptor();
    d.fork.full_snapshot = Support::Supported(());
    d.fork.native_new_seat = Support::Supported(());
    d
}

fn fork_launch(fork: &ResolvedFork) -> LaunchRequest {
    let mut r = request();
    r.operation = fork.request().mode.operation();
    r.identity = fork.request().target.clone();
    r.fork = Some(Box::new(fork.clone()));
    r
}

fn staged_snapshot(fork: &ResolvedFork) -> NativeForkPlan {
    let r = fork.request();
    let path = r.target_backing.clone().unwrap();
    let mut target = r.source.clone();
    target.source = r.target.clone();
    target.native_session = r.target_native_session.clone().unwrap();
    target.backing = Some(path.path());
    target.origin = CaptureOrigin::ExactBacking;
    target.evidence_sha256 = POLICY_HASH;
    NativeForkPlan::FullSnapshot {
        source: Box::new(r.source.clone()),
        target: Box::new(target),
        staging: MaterializeReceipt {
            resources: vec![OwnedResourceReceipt {
                path,
                owner: r.target.clone(),
                operation: r.operation_id.clone(),
                kind: ResourceKind::SessionBacking,
                disposition: ResourceDisposition::OwnedPreserved,
                write_effect: ResourceWriteEffect::Written {
                    bytes_sha256: POLICY_HASH,
                },
                exclusive: true,
                creation_identity: None,
            }],
        },
    }
}

#[test]
fn fork_launch_preflight_uses_only_h2_without_staging_or_false_restart() {
    let d = fork_descriptor();
    let fork = resolve_fork(&d, &hooks(), &new_seat_fork(ForkMode::NewSeatFullSnapshot)).unwrap();
    let r = fork_launch(&fork);
    // H7 fixture always returns an error; this successful F0/H2 path cannot have called it.
    let launch = resolve_launch(&d, &hooks(), &r, Some(&catalog())).unwrap();
    assert_eq!(
        launch.request().identity.generation,
        fork.request().target.generation
    );
    assert!(matches!(
        launch.expected_session(),
        ExpectedSession::SnapshotTarget { .. }
    ));
    let p = FIXTURE.plan(&launch).unwrap();
    assert!(p.arguments.contains(&OsString::from("--resume-path")));
    assert!(p.arguments.contains(
        &fork
            .request()
            .target_backing
            .as_ref()
            .unwrap()
            .path()
            .into_os_string()
    ));
    assert!(validate_launch_plan(&d, &launch, &p).is_ok());
}

#[test]
fn snapshot_target_allocation_is_distinct_and_not_a_turn_branch() {
    let d = fork_descriptor();
    let original = new_seat_fork(ForkMode::NewSeatFullSnapshot);
    let mut r = original.clone();
    r.target_native_session = None;
    assert!(resolve_fork(&d, &hooks(), &r).is_err());
    r = original.clone();
    r.target_backing = None;
    assert!(resolve_fork(&d, &hooks(), &r).is_err());
    r = original.clone();
    r.target_native_session = Some(r.source.native_session.clone());
    assert!(resolve_fork(&d, &hooks(), &r).is_err());
    r = original.clone();
    r.target_backing = Some(OwnedPath::new("/tmp/source".into(), "session.jsonl".into()).unwrap());
    assert!(resolve_fork(&d, &hooks(), &r).is_err());
    r = original;
    r.selected_turn = Some(1);
    assert!(resolve_fork(&d, &hooks(), &r).is_err());
}

#[test]
fn fork_launch_rejects_missing_mixed_or_mismatched_context_before_staging() {
    let d = fork_descriptor();
    let fork = resolve_fork(&d, &hooks(), &new_seat_fork(ForkMode::NewSeatFullSnapshot)).unwrap();
    let original = fork_launch(&fork);
    let mut r = original.clone();
    r.fork = None;
    assert!(resolve_launch(&d, &hooks(), &r, Some(&catalog())).is_err());
    r = original.clone();
    r.operation = Operation::Fresh;
    assert!(resolve_launch(&d, &hooks(), &r, Some(&catalog())).is_err());
    r = original.clone();
    r.mode = LaunchMode::LaunchOnly;
    assert!(resolve_launch(&d, &hooks(), &r, Some(&catalog())).is_err());
    r = original.clone();
    r.identity.generation = Generation(2);
    assert!(resolve_launch(&d, &hooks(), &r, Some(&catalog())).is_err());
    r = original.clone();
    r.resume = Some(ResumeRequest {
        binding: binding(),
        expected_source: identity(),
    });
    assert!(resolve_launch(&d, &hooks(), &r, Some(&catalog())).is_err());
    r = original.clone();
    r.paths.runtime_root = "/wrong-root".into();
    assert!(resolve_launch(&d, &hooks(), &r, Some(&catalog())).is_err());
    r = original;
    r.model = Some("unknown-model".into());
    assert!(matches!(
        resolve_launch(&d, &hooks(), &r, Some(&catalog())),
        Err(ContractError::UnknownModel)
    ));
}

#[test]
fn snapshot_stage_requires_exact_binding_owned_receipt_and_backing_digest() {
    let d = fork_descriptor();
    let fork = resolve_fork(&d, &hooks(), &new_seat_fork(ForkMode::NewSeatFullSnapshot)).unwrap();
    let original = staged_snapshot(&fork);
    assert!(validate_native_fork_plan(&fork, &original).is_ok());
    let mut bad = original.clone();
    if let NativeForkPlan::FullSnapshot { staging, .. } = &mut bad {
        staging.resources.clear();
    }
    assert!(validate_native_fork_plan(&fork, &bad).is_err());
    bad = original.clone();
    if let NativeForkPlan::FullSnapshot { target, .. } = &mut bad {
        target.native_session = NativeSessionId::new("wrong-child").unwrap();
    }
    assert!(validate_native_fork_plan(&fork, &bad).is_err());
    bad = original.clone();
    if let NativeForkPlan::FullSnapshot { target, .. } = &mut bad {
        target.origin = CaptureOrigin::CurrentNativeSession;
    }
    assert!(validate_native_fork_plan(&fork, &bad).is_err());
    bad = original.clone();
    if let NativeForkPlan::FullSnapshot { staging, .. } = &mut bad {
        staging.resources[0].owner = identity();
    }
    assert!(validate_native_fork_plan(&fork, &bad).is_err());
    bad = original.clone();
    if let NativeForkPlan::FullSnapshot { staging, .. } = &mut bad {
        staging.resources[0].exclusive = false;
    }
    assert!(validate_native_fork_plan(&fork, &bad).is_err());
    bad = original;
    if let NativeForkPlan::FullSnapshot { staging, .. } = &mut bad {
        staging.resources[0].write_effect = ResourceWriteEffect::Written { bytes_sha256: HASH };
    }
    assert!(validate_native_fork_plan(&fork, &bad).is_err());
}

#[test]
fn in_window_stage_cannot_become_a_new_seat_or_exit_command() {
    let d = descriptor();
    let fork = resolve_fork(&d, &hooks(), &fork_request(ForkMode::InWindowBranch)).unwrap();
    assert!(validate_native_fork_plan(
        &fork,
        &NativeForkPlan::InWindow {
            control: NativeControl::BranchToTurn(1)
        }
    )
    .is_ok());
    assert!(validate_native_fork_plan(
        &fork,
        &NativeForkPlan::InWindow {
            control: NativeControl::Exit
        }
    )
    .is_err());
    assert!(validate_native_fork_plan(
        &fork,
        &NativeForkPlan::InWindow {
            control: NativeControl::BranchCurrent
        }
    )
    .is_err());
    assert!(resolve_launch(&d, &hooks(), &fork_launch(&fork), Some(&catalog())).is_err());
    let mut d = descriptor();
    d.input.profiles = Support::Unverified(NO);
    assert!(matches!(
        resolve_fork(&d, &hooks(), &fork_request(ForkMode::InWindowBranch)),
        Err(ContractError::Unverified { .. })
    ));
}

#[test]
fn native_new_seat_plans_parent_argument_but_does_not_resume_parent() {
    let d = fork_descriptor();
    let fork = resolve_fork(&d, &hooks(), &new_seat_fork(ForkMode::NativeNewSeat)).unwrap();
    let stage = NativeForkPlan::NativeNewSeat {
        source: Box::new(fork.request().source.clone()),
        target: fork.request().target.clone(),
    };
    assert!(validate_native_fork_plan(&fork, &stage).is_ok());
    let launch = resolve_launch(&d, &hooks(), &fork_launch(&fork), Some(&catalog())).unwrap();
    assert_eq!(
        launch.expected_session(),
        &ExpectedSession::CaptureAfterNativeFork {
            parent: fork.request().source.native_session.clone()
        }
    );
    let mut p = FIXTURE.plan(&launch).unwrap();
    assert!(p.arguments.contains(&OsString::from("--fork-parent")));
    assert!(validate_launch_plan(&d, &launch, &p).is_ok());
    p.expected_session = ExpectedSession::Resume(Box::new(fork.request().source.clone()));
    assert!(validate_launch_plan(&d, &launch, &p).is_err());
}

#[test]
fn terminal_policy_rejects_rpc_and_worker_input_still_requires_h6_without_startup_modals() {
    let d = descriptor();
    assert!(matches!(
        d.input.resolve(
            &native(),
            "fixture-tui",
            Operation::OrdinarySend,
            Channel::Acp
        ),
        Err(ContractError::Unsupported { .. })
    ));
    let mut d = descriptor();
    d.startup.interactive = false;
    let mut h = hooks();
    h.interaction = HookBinding::NotRequired(NO);
    let mut r = request();
    r.bypass = false;
    assert!(matches!(
        resolve_launch(&d, &h, &r, Some(&catalog())),
        Err(ContractError::MissingHook("H6 InteractionHook"))
    ));
}

#[test]
fn uncertain_writes_remain_in_partial_receipts_and_never_complete_snapshot_stage() {
    let d = fork_descriptor();
    let fork = resolve_fork(&d, &hooks(), &new_seat_fork(ForkMode::NewSeatFullSnapshot)).unwrap();
    for auxiliary in [false, true] {
        let mut plan = staged_snapshot(&fork);
        if let NativeForkPlan::FullSnapshot { staging, .. } = &mut plan {
            if auxiliary {
                let mut uncertain = staging.resources[0].clone();
                uncertain.path =
                    OwnedPath::new(request().paths.runtime_root, "sidecar".into()).unwrap();
                uncertain.kind = ResourceKind::Prompt;
                uncertain.disposition = ResourceDisposition::OwnedRemovable;
                uncertain.write_effect = ResourceWriteEffect::MayHaveWritten;
                staging.resources.push(uncertain);
            } else {
                staging.resources[0].write_effect = ResourceWriteEffect::MayHaveWritten;
            }
            let failure = PartialFailure {
                error: ContractError::Invalid("write observation failed"),
                receipt: staging.clone(),
            };
            assert!(failure
                .receipt
                .resources
                .iter()
                .any(|r| r.write_effect == ResourceWriteEffect::MayHaveWritten));
        }
        assert_eq!(
            validate_native_fork_plan(&fork, &plan),
            Err(ContractError::Invalid(
                "snapshot stage has uncertain writes"
            ))
        );
    }
}

#[test]
fn read_bounds_are_finite_and_positive() {
    assert!(ReadBounds {
        deadline: Duration::ZERO,
        max_output_bytes: 10
    }
    .validate()
    .is_err());
    assert!(ReadBounds {
        deadline: Duration::from_secs(1),
        max_output_bytes: 0
    }
    .validate()
    .is_err());
    assert!(ReadBounds {
        deadline: Duration::from_secs(1),
        max_output_bytes: 1024
    }
    .validate()
    .is_ok());
}

#[test]
fn new_seat_fork_runs_in_its_own_cwd_and_a_preassigned_child_is_typed() {
    let d = fork_descriptor();
    let mut request = new_seat_fork(ForkMode::NativeNewSeat);
    // A private-primary target never shares the parent's captured cwd.
    request.cwd = CwdIdentity { path: "/fixture/child-primary".into(), identity: HASH };
    let fork = resolve_fork(&d, &hooks(), &request).unwrap();
    let mut launch = fork_launch(&fork);
    launch.paths.cwd = request.cwd.clone();
    assert!(matches!(
        resolve_launch(&d, &hooks(), &launch, Some(&catalog())).unwrap().expected_session(),
        ExpectedSession::CaptureAfterNativeFork { .. }
    ));
    // An in-window branch stays in the parent's own cwd.
    let mut in_window = fork_request(ForkMode::InWindowBranch);
    in_window.cwd = request.cwd.clone();
    assert!(resolve_fork(&descriptor(), &hooks(), &in_window).is_err());
    // Preassigned-session providers carry the derived child, never the parent.
    let mut d = fork_descriptor();
    d.session.fresh = FreshSession::Preassigned;
    let fork = resolve_fork(&d, &hooks(), &request).unwrap();
    let mut launch = fork_launch(&fork);
    launch.paths.cwd = request.cwd.clone();
    assert!(resolve_launch(&d, &hooks(), &launch, Some(&catalog())).is_err(), "a preassigned child is required");
    let child = NativeSessionId::new("native-child").unwrap();
    launch.preassigned_session = Some(child.clone());
    assert_eq!(
        resolve_launch(&d, &hooks(), &launch, Some(&catalog())).unwrap().expected_session(),
        &ExpectedSession::PreassignedNativeFork { parent: request.source.native_session.clone(), child }
    );
    launch.preassigned_session = Some(request.source.native_session.clone());
    assert!(resolve_launch(&d, &hooks(), &launch, Some(&catalog())).is_err());
    // Mode policy: the native facet first; otherwise its own refusal reason.
    assert_eq!(select_new_seat_mode(&d).unwrap(), ForkMode::NativeNewSeat);
    assert!(matches!(select_new_seat_mode(&descriptor()), Err(ContractError::Unverified { .. })));
    let stage = native_new_seat_stage(&fork).unwrap();
    assert!(validate_native_fork_plan(&fork, &stage).is_ok());
}
