//! Antigravity's launch and interaction capabilities. The leader is independent.
use crate::contract::{descriptor::*, types::*};

pub const ID: &str = "agy_tui";
pub const UNVERIFIED: Reason = Reason {
    code: "agy-native-admission-missing",
    message: "No native evidence for this Antigravity capability",
};
const EFFORT: Reason = Reason {
    code: "agy-effort-in-model-id",
    message: "Select the reasoning tier in the exact Antigravity model ID",
};
const AUTH: Reason = Reason {
    code: "agy-native-subscription-only",
    message: "Antigravity requires an existing native subscription",
};
pub(super) const FORK: Reason = Reason {
    code: "agy-fork-not-admitted",
    message: "Antigravity native fork has not been verified",
};
const STARTUP: Reason = Reason {
    code: "agy-no-startup-consent",
    message: "Unexpected startup screens require operator attention",
};

pub static AGY_DESCRIPTOR: ProviderDescriptor = ProviderDescriptor {
    identity: IdentityFacet {
        id: ID,
        display_name: "Antigravity CLI",
        binary: "agy",
        aliases: &["agy"],
        leader: Support::Unverified(UNVERIFIED),
    },
    model: ModelFacet {
        selection: Support::Supported(ModelSelection::ExactCatalogId),
        omitted: OmittedModel::Reject,
        catalog: Support::Supported(super::CATALOG_SOURCE),
    },
    effort: EffortFacet {
        admission: [const { EffortAdmission::IgnoreWithReason(EFFORT) }; 6],
        carrier: Support::Unsupported(EFFORT),
        inherit_team_default: false,
        model_dependent: false,
    },
    auth: AuthFacet {
        subscription: Support::Supported(AuthMechanism::NativeExistingSession),
        official_api: Support::Unsupported(AUTH),
        compatible_api: Support::Unsupported(AUTH),
    },
    bypass: BypassFacet {
        intent: Support::Supported(BypassPolicy {
            enabled_arguments: &["--dangerously-skip-permissions"],
            requires_startup_consent: false,
        }),
    },
    prompt: PromptFacet {
        carrier: Support::Supported(PromptCarrier::ScopedFile),
    },
    mcp: McpFacet {
        carrier: Support::Supported(McpCarrier::ScopedConfig),
        scope: ResourceScope::RuntimeRoot,
        tools: &TEAM_TOOLS,
        isolation: McpIsolation::AmbientExcluded,
    },
    tool_names: ToolNameFacet {
        naming: Support::Supported(ToolNaming::RuntimeBound),
    },
    session: SessionFacet {
        fresh: FreshSession::CaptureAfterLaunch,
        resume: Support::Supported(ResumeMode::ExactId),
    },
    fork: ForkFacet {
        in_window: Support::Unverified(FORK),
        full_snapshot: Support::Unverified(FORK),
        native_new_seat: Support::Unverified(FORK),
        allowed_auth: &[],
    },
    input: InputFacet {
        busy_submit: BusySubmit::SingleEnter,
        profiles: Support::Supported(super::PROFILES),
    },
    startup: StartupFacet {
        interactive: true,
        authorized_consent: Support::Unsupported(STARTUP),
    },
    probe_sources: ProbeSourcesFacet {
        process: Support::Supported(ProbeSource::Host),
        pane: Support::Supported(ProbeSource::NativeSurface),
        server: Support::Supported(ProbeSource::ServerLifecycle),
        client_binding: Support::Supported(ProbeSource::NativeRuntime),
        round_trip: Support::Supported(ProbeSource::NativeRuntime),
        semantic: Support::Supported(ProbeSource::NativeSurface),
    },
    workspace: WorkspaceFacet {
        config_scope: ResourceScope::RuntimeRoot,
        shared_cwd: true,
        requires_materialization_lease: true,
    },
    teardown: TeardownFacet {
        resources: &[
            ResourcePolicy {
                kind: ResourceKind::AgentConfig,
                disposition: ResourceDisposition::OwnedRemovable,
            },
            ResourcePolicy {
                kind: ResourceKind::McpConfig,
                disposition: ResourceDisposition::OwnedRemovable,
            },
            ResourcePolicy {
                kind: ResourceKind::SessionBacking,
                disposition: ResourceDisposition::OwnedPreserved,
            },
            ResourcePolicy {
                kind: ResourceKind::GlobalSettings,
                disposition: ResourceDisposition::Forbidden,
            },
            ResourcePolicy {
                kind: ResourceKind::NativeDatabase,
                disposition: ResourceDisposition::Forbidden,
            },
        ],
    },
};
