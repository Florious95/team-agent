//! Codex CLI fifteen facets. Data only: argv, grammar and probes live in the
//! sibling modules; nothing here reads the environment or runs a process.
use crate::contract::{descriptor::*, types::*};

/// The canonical contract key compiled specs and state carry. Role documents
/// may declare the shared legacy key `codex` with `contract_runtime: true`.
pub const ID: &str = "codex_tui";
pub const UNVERIFIED: Reason = Reason { code: "codex-native-admission-missing", message: "This Codex capability lacks scoped native evidence; no legacy or other-provider fallback is allowed" };
const STARTUP: Reason = Reason { code: "codex-startup-modals-not-keyed", message: "Update checks are disabled by argv; project trust follows native policy and no startup key is automatically authorized" };
pub const APP_SERVER: &str = "codex_app_server";
pub static CODEX_DESCRIPTOR: ProviderDescriptor = descriptor(false);
pub static APP_SERVER_DESCRIPTOR: ProviderDescriptor = descriptor(true);
const fn descriptor(structured: bool) -> ProviderDescriptor {
    ProviderDescriptor {
        identity: IdentityFacet {
            id: if structured { APP_SERVER } else { ID },
            display_name: if structured {
                "Codex app-server"
            } else {
                "Codex CLI (contract)"
            },
            binary: "codex",
            aliases: &[],
            leader: Support::Unverified(UNVERIFIED),
        },
        model: ModelFacet {
            selection: Support::Supported(ModelSelection::ExactCatalogId),
            omitted: OmittedModel::Reject,
            catalog: Support::Supported(super::catalog::CATALOG_SOURCE),
        },
        // Each catalog model lists its own reasoning levels; `ultra` (client
        // delegation) passes verbatim where listed and is never clamped to max.
        effort: EffortFacet {
            admission: [const { EffortAdmission::Pass }; 6],
            carrier: Support::Supported(ValueCarrier::ConfigArgument {
                flag: "-c",
                key: "model_reasoning_effort",
            }),
            inherit_team_default: false,
            model_dependent: true,
        },
        auth: AuthFacet {
            subscription: Support::Supported(AuthMechanism::NativeExistingSession),
            official_api: Support::Unverified(UNVERIFIED),
            compatible_api: Support::Unverified(UNVERIFIED),
        },
        bypass: BypassFacet {
            intent: Support::Supported(BypassPolicy {
                enabled_arguments: if structured {
                    &[
                        "-c",
                        "approval_policy=\"never\"",
                        "-c",
                        "sandbox_mode=\"danger-full-access\"",
                    ]
                } else {
                    &["--dangerously-bypass-approvals-and-sandbox"]
                },
                requires_startup_consent: false,
            }),
        },
        prompt: PromptFacet {
            carrier: Support::Supported(PromptCarrier::Argv),
        },
        // `-c mcp_servers.<key>.*` exists only for this invocation. Account/native
        // servers from the user's config coexist; only this generation's owned
        // server and same-connection facts confer Team identity.
        mcp: McpFacet {
            carrier: Support::Supported(McpCarrier::Argv),
            scope: ResourceScope::RuntimeRoot,
            tools: &TEAM_TOOLS,
            isolation: McpIsolation::OwnedServerIsolated,
        },
        tool_names: ToolNameFacet {
            naming: Support::Supported(ToolNaming::RuntimeBound),
        },
        session: SessionFacet {
            fresh: FreshSession::CaptureAfterLaunch,
            resume: Support::Supported(ResumeMode::ExactId),
        },
        // A new seat forks natively with `codex fork <parent uuid>` (0.160.1: the
        // parent resolves by ID from another cwd; the child thread records
        // `forked_from_id` and the new cwd; the parent is untouched).
        fork: ForkFacet {
            in_window: Support::Unverified(UNVERIFIED),
            full_snapshot: Support::Unverified(UNVERIFIED),
            native_new_seat: if structured {
                Support::Unverified(UNVERIFIED)
            } else {
                Support::Supported(())
            },
            allowed_auth: &[AuthMode::NativeSubscription],
        },
        input: InputFacet {
            busy_submit: BusySubmit::SingleEnter,
            profiles: Support::Supported(if structured {
                super::interaction::APP_PROFILES
            } else {
                super::interaction::PROFILES
            }),
        },
        startup: StartupFacet {
            interactive: !structured,
            authorized_consent: Support::Unsupported(STARTUP),
        },
        probe_sources: ProbeSourcesFacet {
            process: Support::Supported(ProbeSource::Host),
            pane: Support::Supported(if structured {
                ProbeSource::Host
            } else {
                ProbeSource::NativeSurface
            }),
            server: Support::Supported(ProbeSource::ServerLifecycle),
            client_binding: Support::Supported(ProbeSource::NativeRuntime),
            round_trip: Support::Supported(ProbeSource::NativeRuntime),
            semantic: Support::Supported(if structured {
                ProbeSource::NativeRuntime
            } else {
                ProbeSource::NativeSurface
            }),
        },
        workspace: WorkspaceFacet {
            config_scope: ResourceScope::RuntimeRoot,
            shared_cwd: true,
            requires_materialization_lease: true,
        },
        teardown: TeardownFacet {
            resources: &[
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
    }
}
