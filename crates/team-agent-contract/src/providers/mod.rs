//! Provider-specific contract leaves; registration is owned by the host application.
pub mod agy;
pub mod claude;
pub mod codex;
pub mod cursor;
pub mod grok_build;
pub mod pi;

pub mod claude_stream;
pub mod cursor_acp;
pub mod grok_acp;

use crate::contract::{
    descriptor::*,
    hooks::ReadBounds,
    plan::{CatalogObservation, EnvironmentDelta, LaunchEntrypoint},
    types::*,
};
use crate::host::command::PublicCommand;
use crate::structured::Dialect;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::Duration,
};

pub static STRUCTURED: &[&StructuredLeaf] =
    &[&grok_acp::LEAF, &cursor_acp::LEAF, &claude_stream::LEAF];

pub fn structured_leaf(id: &str) -> Option<&'static StructuredLeaf> {
    STRUCTURED
        .iter()
        .copied()
        .find(|leaf| leaf.descriptor.identity.id == id)
}

/// Ownership is an exact registry decision, not an input-profile capability.
pub fn owned_relay_worker(id: &str) -> bool {
    id == codex::APP_SERVER || structured_leaf(id).is_some()
}

pub struct StructuredLeaf {
    pub descriptor: ProviderDescriptor,
    pub launch: Support<Launch>,
}

/// Discovery must check the version through the public PATH command and
/// return the independently observed image, never an alternative launch path.
#[derive(Clone)]
pub struct Installation {
    pub launcher: LaunchEntrypoint,
    pub engine: PathBuf,
    pub catalog: CatalogObservation,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct Tools {
    pub executable: PathBuf,
    pub arguments: Vec<String>,
    pub environment: BTreeMap<String, String>,
}

/// Delivered in the private grant, never forwarded as a native argument.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct Session {
    pub cwd: PathBuf,
    pub tools: Tools,
    pub model: String,
    pub effort: Option<String>,
    pub prompt: String,
    pub bypass: bool,
    pub resume: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub arguments: Vec<String>,
}

pub struct Invocation {
    pub arguments: Vec<String>,
    pub environment: EnvironmentDelta,
}

/// Admission is separate from evidence. A leaf may allow a session even
/// when the peer cannot confirm the requested model, or reject it with Err.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelVerification {
    Verified,
    Unverified,
}

pub struct Launch {
    pub discover: fn(&PublicCommand, &Path, ReadBounds) -> Result<Installation, ContractError>,
    pub server_key: fn(&InstanceIdentity) -> String,
    pub invocation: fn(&Session) -> Result<Invocation, ContractError>,
    pub dialect: fn(&Session) -> Result<Box<dyn Dialect>, String>,
    pub accept_model: fn(&str, Option<&str>) -> Result<ModelVerification, String>,
    /// Close stdin first. Escalate to TERM after this grace period, then
    /// enforce the supervisor's hard deadline.
    pub eof_grace: Duration,
}

impl Launch {
    pub fn verify_model(
        &self,
        requested: &str,
        observed: Option<&str>,
    ) -> Result<ModelVerification, String> {
        let observed = observed.filter(|id| !id.trim().is_empty());
        let outcome = (self.accept_model)(requested, observed)?;
        Ok(if observed.is_some() {
            outcome
        } else {
            ModelVerification::Unverified
        })
    }
}

pub const UNVERIFIED: Reason = Reason {
    code: "structured-unverified",
    message: "Native launch has not been verified",
};

const fn unverified(
    id: &'static str,
    binary: &'static str,
    reason: &'static str,
) -> StructuredLeaf {
    use Support::Unverified;
    StructuredLeaf {
        launch: Unverified(Reason {
            message: reason,
            ..UNVERIFIED
        }),
        descriptor: ProviderDescriptor {
            identity: IdentityFacet {
                id,
                display_name: id,
                binary,
                aliases: &[],
                leader: Unverified(UNVERIFIED),
            },
            model: ModelFacet {
                selection: Unverified(UNVERIFIED),
                omitted: OmittedModel::Reject,
                catalog: Unverified(UNVERIFIED),
            },
            effort: EffortFacet {
                admission: [const { EffortAdmission::Reject(UNVERIFIED) }; 6],
                carrier: Unverified(UNVERIFIED),
                inherit_team_default: false,
                model_dependent: false,
            },
            auth: AuthFacet {
                subscription: Unverified(UNVERIFIED),
                official_api: Unverified(UNVERIFIED),
                compatible_api: Unverified(UNVERIFIED),
            },
            bypass: BypassFacet {
                intent: Unverified(UNVERIFIED),
            },
            prompt: PromptFacet {
                carrier: Unverified(UNVERIFIED),
            },
            mcp: McpFacet {
                carrier: Unverified(UNVERIFIED),
                scope: ResourceScope::RuntimeRoot,
                tools: &TEAM_TOOLS,
                isolation: McpIsolation::Unverified,
            },
            tool_names: ToolNameFacet {
                naming: Unverified(UNVERIFIED),
            },
            session: SessionFacet {
                fresh: FreshSession::CaptureAfterLaunch,
                resume: Unverified(UNVERIFIED),
            },
            fork: ForkFacet {
                in_window: Unverified(UNVERIFIED),
                full_snapshot: Unverified(UNVERIFIED),
                native_new_seat: Unverified(UNVERIFIED),
                allowed_auth: &[AuthMode::NativeSubscription],
            },
            input: InputFacet {
                busy_submit: BusySubmit::SingleEnter,
                profiles: Unverified(UNVERIFIED),
            },
            startup: StartupFacet {
                interactive: false,
                authorized_consent: Unverified(UNVERIFIED),
            },
            probe_sources: ProbeSourcesFacet {
                process: Unverified(UNVERIFIED),
                pane: Unverified(UNVERIFIED),
                server: Unverified(UNVERIFIED),
                client_binding: Unverified(UNVERIFIED),
                round_trip: Unverified(UNVERIFIED),
                semantic: Unverified(UNVERIFIED),
            },
            workspace: WorkspaceFacet {
                config_scope: ResourceScope::RuntimeRoot,
                shared_cwd: true,
                requires_materialization_lease: true,
            },
            teardown: TeardownFacet { resources: &[] },
        },
    }
}
