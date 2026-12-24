//! Native Claude Code worker. The relay owns the process and the inbox;
//! this leaf owns CLI arguments, session identity and the JSON wire format.
mod launch;
mod stream_json;

use super::{Launch, ModelVerification, StructuredLeaf, UNVERIFIED};
use crate::contract::{
    delivery::{InputProfile, ProfileIdentity},
    descriptor::*,
    types::{Support::*, *},
};
use std::time::Duration;

pub const ID: &str = "claude_stream";
const SERVER: &str = "team_orchestrator";
const UI: &str = "stream-json";
const CATALOG: CatalogSource = CatalogSource {
    arguments: &["--version"],
    schema: "claude-stream-version-v1",
};
const PLATFORM: Platform = if cfg!(target_os = "macos") {
    Platform::MacOs
} else if cfg!(target_os = "linux") {
    Platform::Linux
} else {
    Platform::Windows
};

pub static LEAF: StructuredLeaf = StructuredLeaf {
    launch: Supported(Launch {
        discover: launch::discover,
        server_key: |_| SERVER.into(),
        invocation: launch::invocation,
        dialect: stream_json::dialect,
        // Initialize normally has no selected model. Claude reports the actual
        // model on system/init, which the dialect checks on every turn.
        accept_model: |expected, actual| match actual {
            None => Ok(ModelVerification::Unverified),
            Some(model) if model == expected => Ok(ModelVerification::Verified),
            Some(_) => Err("claude model mismatch".into()),
        },
        eof_grace: Duration::from_secs(2),
    }),
    descriptor: ProviderDescriptor {
        identity: IdentityFacet {
            id: ID,
            display_name: "Claude Code (stream-json)",
            binary: "claude",
            aliases: &[],
            leader: Unverified(UNVERIFIED),
        },
        model: ModelFacet {
            selection: Supported(ModelSelection::NativeDefaultOrOpaqueId),
            omitted: OmittedModel::Reject,
            catalog: Supported(CATALOG),
        },
        effort: EffortFacet {
            admission: [
                EffortAdmission::Pass,
                EffortAdmission::Pass,
                EffortAdmission::Pass,
                EffortAdmission::Pass,
                EffortAdmission::Pass,
                EffortAdmission::Reject(Reason {
                    code: "claude-stream-effort",
                    message: "Claude Code accepts low, medium, high, xhigh or max",
                }),
            ],
            // The plan carries the private relay grant; its effort field
            // must reproduce the same --effort pair at native launch.
            carrier: Supported(ValueCarrier::ConfigArgument {
                flag: "--effort",
                key: "effort",
            }),
            inherit_team_default: false,
            model_dependent: false,
        },
        auth: AuthFacet {
            subscription: Supported(AuthMechanism::NativeExistingSession),
            official_api: Unverified(UNVERIFIED),
            compatible_api: Unverified(UNVERIFIED),
        },
        bypass: BypassFacet {
            intent: Supported(BypassPolicy {
                enabled_arguments: &["--dangerously-skip-permissions"],
                requires_startup_consent: false,
            }),
        },
        prompt: PromptFacet {
            carrier: Supported(PromptCarrier::Argv),
        },
        mcp: McpFacet {
            carrier: Supported(McpCarrier::Argv),
            scope: ResourceScope::RuntimeRoot,
            tools: &TEAM_TOOLS,
            isolation: McpIsolation::OwnedServerIsolated,
        },
        tool_names: ToolNameFacet {
            naming: Supported(ToolNaming::RuntimeBound),
        },
        // The leaf allocates --session-id before spawn. The host records it
        // only after this generation's initialize response.
        session: SessionFacet {
            fresh: FreshSession::CaptureAfterLaunch,
            resume: Supported(ResumeMode::ExactId),
        },
        fork: ForkFacet {
            in_window: Unverified(UNVERIFIED),
            full_snapshot: Unverified(UNVERIFIED),
            native_new_seat: Unverified(UNVERIFIED),
            allowed_auth: &[AuthMode::NativeSubscription],
        },
        input: InputFacet {
            busy_submit: BusySubmit::SingleEnter,
            profiles: Supported(&[InputProfile {
                id: "claude-stream-json-v1",
                identity: ProfileIdentity::RuntimeCaptured,
                harness: "claude",
                ui: UI,
                platform: PLATFORM,
                channel: Channel::DirectStdin,
                // claude-stream-json-v1:initialize;single-flight;queued-or-started;result;close-stdin
                policy_sha256: Digest([
                    152, 228, 52, 220, 131, 217, 89, 167, 46, 187, 39, 131, 250, 229, 36, 12, 178,
                    170, 115, 246, 17, 132, 125, 102, 162, 87, 222, 158, 216, 239, 211, 247,
                ]),
                operations: &[
                    Operation::FirstBusiness,
                    Operation::OrdinarySend,
                    Operation::SessionInspect,
                    Operation::Stop,
                ],
                policy: Unsupported(Reason {
                    code: "structured-no-keys",
                    message: "Only the stream-json relay can submit input",
                }),
            }]),
        },
        startup: StartupFacet {
            interactive: false,
            authorized_consent: Unverified(UNVERIFIED),
        },
        probe_sources: ProbeSourcesFacet {
            process: Supported(ProbeSource::Host),
            pane: Supported(ProbeSource::Host),
            server: Supported(ProbeSource::ServerLifecycle),
            client_binding: Supported(ProbeSource::NativeRuntime),
            round_trip: Supported(ProbeSource::NativeRuntime),
            semantic: Unverified(UNVERIFIED),
        },
        workspace: WorkspaceFacet {
            config_scope: ResourceScope::RuntimeRoot,
            shared_cwd: true,
            requires_materialization_lease: true,
        },
        teardown: TeardownFacet { resources: &[] },
    },
};
