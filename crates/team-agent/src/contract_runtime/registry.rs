//! The sole new-runtime provider registry. This is not an admission claim:
//! the descriptor's Unverified gates still apply to each requested operation.
use std::collections::BTreeMap;
use std::path::PathBuf;
use team_agent_contract::contract::{
    descriptor::{ProviderDescriptor, ToolNaming},
    types::InstanceIdentity,
    hooks::{PlanHook, ProviderHooks},
    plan::{CatalogObservation, LaunchEntrypoint, LaunchPlan, ResolvedLaunch},
    types::{ContractError, HookBinding, NativeIdentity},
};
use team_agent_contract::providers::{self, Installation, Tools};
use super::structured_leaf;
use team_agent_contract::kiro::{self, KiroAdapter, KIRO_DESCRIPTOR};
use team_agent_contract::providers::agy::{self, AgyAdapter, AGY_DESCRIPTOR};
use team_agent_contract::providers::codex::{self, CodexAdapter, CODEX_DESCRIPTOR};
use team_agent_contract::providers::claude::{self, ClaudeAdapter, CLAUDE_DESCRIPTOR};
use team_agent_contract::providers::cursor::{self, CursorAdapter, CURSOR_DESCRIPTOR};
use team_agent_contract::providers::grok_build::{self, GrokAdapter, GROK_BUILD_DESCRIPTOR};
use team_agent_contract::providers::pi::{self, PiAdapter, PI_DESCRIPTOR};
use team_agent_contract::runtime::{
    delivery::{ControlDefinition, StartupDefinition},
    native_panel::SessionPanelPolicy,
};

const DESCRIPTORS: &[&ProviderDescriptor] = &[
    &KIRO_DESCRIPTOR,
    &CURSOR_DESCRIPTOR,
    &GROK_BUILD_DESCRIPTOR,
    &CODEX_DESCRIPTOR,
    &codex::APP_SERVER_DESCRIPTOR,
    &PI_DESCRIPTOR,
    &CLAUDE_DESCRIPTOR,
    &AGY_DESCRIPTOR,
];
/// Declaration names that select a leaf: Cursor's legacy key, its npm
/// package/public command and its binary; the public names of Codex.
/// `grok` and `agy` are runtime aliases. Compiled specs and new state carry
/// canonical ids. Persisted legacy Cursor/Codex rows keep their keys and are
/// never reclassified ([`descriptor`] does not match them). Leaders are not
/// leaves: `team-agent
/// codex|grok` keep their own launchers. Claude Code and Pi names keep their
/// legacy runtimes and select no leaf.
const TRANSITION: &[(&str, &ProviderDescriptor)] = &[
    ("cursor_agent", &CURSOR_DESCRIPTOR), ("cursor-agent", &CURSOR_DESCRIPTOR), ("agent", &CURSOR_DESCRIPTOR),
    ("codex", &CODEX_DESCRIPTOR), ("codex_cli", &CODEX_DESCRIPTOR), ("codex-cli", &CODEX_DESCRIPTOR),
];

/// One provider's public command route: the PATH-selected entry the pane execs
/// by bare name and the native image that route must exec into.
#[derive(Clone)]
pub enum NativeRuntime {
    Kiro(kiro::native::RuntimeInstallation),
    Cursor(cursor::native::RuntimeInstallation),
    GrokBuild(grok_build::native::RuntimeInstallation),
    Codex(codex::launcher::RuntimeInstallation),
    Pi(pi::launcher::RuntimeInstallation),
    Claude(claude::launcher::RuntimeInstallation),
    Agy(agy::native::RuntimeInstallation),
    Structured(Installation),
}

impl NativeRuntime {
    pub fn launcher(&self) -> LaunchEntrypoint {
        match self {
            Self::Kiro(runtime) => runtime.launcher(),
            Self::Cursor(runtime) => runtime.launcher(),
            Self::GrokBuild(runtime) => runtime.launcher(),
            Self::Codex(runtime) => runtime.launcher(),
            Self::Pi(runtime) => runtime.launcher(),
            Self::Claude(runtime) => runtime.launcher(),
            Self::Agy(runtime) => runtime.launcher(),
            Self::Structured(runtime) => runtime.launcher.clone(),
        }
    }

    pub fn engine(&self) -> &PathBuf {
        match self {
            Self::Kiro(runtime) => &runtime.engine,
            Self::Cursor(runtime) => &runtime.engine,
            Self::GrokBuild(runtime) => &runtime.engine,
            Self::Codex(runtime) => &runtime.engine,
            Self::Pi(runtime) => &runtime.engine,
            Self::Claude(runtime) => &runtime.engine,
            Self::Agy(runtime) => &runtime.engine,
            Self::Structured(runtime) => &runtime.engine,
        }
    }

    pub fn native(&self) -> &NativeIdentity {
        match self {
            Self::Kiro(runtime) => &runtime.native,
            Self::Cursor(runtime) => &runtime.native,
            Self::GrokBuild(runtime) => &runtime.native,
            Self::Codex(runtime) => &runtime.native,
            Self::Pi(runtime) => &runtime.native,
            Self::Claude(runtime) => &runtime.native,
            Self::Agy(runtime) => &runtime.native,
            Self::Structured(runtime) => &runtime.catalog.native,
        }
    }

    pub fn bind_catalog(&self, catalog: &CatalogObservation) -> Result<CatalogObservation, ContractError> {
        match self {
            Self::Kiro(runtime) => runtime.bind_catalog(catalog),
            Self::Cursor(runtime) => runtime.bind_catalog(catalog),
            Self::GrokBuild(runtime) => runtime.bind_catalog(catalog),
            Self::Codex(runtime) => runtime.bind_catalog(catalog),
            Self::Pi(runtime) => runtime.bind_catalog(catalog),
            Self::Claude(runtime) => runtime.bind_catalog(catalog),
            Self::Agy(runtime) => runtime.bind_catalog(catalog),
            Self::Structured(runtime) => if &runtime.catalog == catalog {
                Ok(catalog.clone())
            } else {
                Err(ContractError::Mismatch("structured catalog"))
            },
        }
    }
}

/// Leaf selection stays here; the framework, lifecycle and outbox remain shared.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum NativeProvider {
    Kiro,
    Cursor,
    GrokBuild,
    Codex,
    CodexAppServer,
    Pi,
    Claude,
    Agy,
    Structured(&'static ProviderDescriptor),
}

impl NativeProvider {
    pub fn descriptor(self) -> &'static ProviderDescriptor {
        match self {
            Self::Kiro => &KIRO_DESCRIPTOR,
            Self::Cursor => &CURSOR_DESCRIPTOR,
            Self::GrokBuild => &GROK_BUILD_DESCRIPTOR,
            Self::Codex => &CODEX_DESCRIPTOR,
            Self::CodexAppServer=>&codex::APP_SERVER_DESCRIPTOR,
            Self::Pi => &PI_DESCRIPTOR,
            Self::Claude => &CLAUDE_DESCRIPTOR,
            Self::Agy => &AGY_DESCRIPTOR,
            Self::Structured(d) => d,
        }
    }

    pub fn action_budget(self) -> std::time::Duration {
        // Kiro's existing budget is unchanged; Cursor's measured cold-ready
        // path needs a larger finite bound, not an unbounded readiness wait.
        std::time::Duration::from_secs(match self {
            Self::Kiro => 30,
            Self::Cursor
            | Self::GrokBuild
            | Self::Codex
            | Self::CodexAppServer
            | Self::Pi
            | Self::Claude
            | Self::Agy | Self::Structured(_) => 90,
        })
    }

    pub fn controls(self) -> &'static [ControlDefinition] {
        match self {
            Self::Kiro => kiro::interaction::CONTROLS,
            Self::Cursor => cursor::interaction::CONTROLS,
            Self::GrokBuild => grok_build::interaction::CONTROLS,
            Self::Codex => codex::interaction::CONTROLS,
            Self::CodexAppServer | Self::Structured(_) => &[],
            Self::Pi => pi::interaction::CONTROLS,
            Self::Claude => claude::interaction::CONTROLS,
            Self::Agy => agy::CONTROLS,
        }
    }


    /// These providers use the separately fenced native tool-roundtrip ledger,
    /// never a guessed neutral tools panel or another provider's inspector.
    pub fn uses_tool_roundtrips(self) -> bool {
        matches!(
            self,
            Self::Cursor
                | Self::GrokBuild
                | Self::Codex
                | Self::CodexAppServer
                | Self::Pi
                | Self::Claude
                | Self::Agy | Self::Structured(_)
        )
    }

    pub fn startup(self) -> Option<&'static StartupDefinition> {
        match self {
            Self::GrokBuild => Some(&grok_build::interaction::STARTUP),
            Self::CodexAppServer | Self::Structured(_) => None,
            Self::Kiro | Self::Cursor | Self::Codex | Self::Pi | Self::Claude | Self::Agy => None,
        }
    }

    pub fn session_panel(self) -> Option<&'static SessionPanelPolicy> {
        match self {
            Self::GrokBuild => Some(&grok_build::interaction::SESSION_PANEL),
            Self::CodexAppServer | Self::Structured(_) => None,
            // `/status` and `/session` print history cards, not modals: nothing to close.
            Self::Kiro | Self::Cursor | Self::Codex | Self::Pi | Self::Claude | Self::Agy => None,
        }
    }


    pub fn server_key_for(self, identity: &InstanceIdentity) -> Result<String, ContractError> {
        match self {
            Self::GrokBuild => Ok(grok_build::server_key(identity)),
            Self::Codex | Self::CodexAppServer => Ok(codex::server_key(identity)),
            Self::Pi => Ok(pi::server_key(identity)),
            Self::Claude => Ok(claude::server_key(identity)),
            Self::Agy => Ok(agy::server_name(identity)),
            Self::Structured(d) => Ok((structured_leaf::leaf_launch(d)?.server_key)(identity)),
            Self::Kiro | Self::Cursor => Ok(self.server_key()?.into()),
        }
    }

    pub fn server_key(self) -> Result<&'static str, ContractError> {
        match self.descriptor().tool_names.naming.require("tool naming")? {
            ToolNaming::StaticServer { key } => Ok(key),
            ToolNaming::RuntimeBound => Err(ContractError::Invalid("runtime server-key receipt required")),
        }
    }

    pub fn adapter(
        self,
        executable: PathBuf,
        arguments: Vec<String>,
        environment: BTreeMap<String, String>,
    ) -> Result<NativeAdapter, ContractError> {
        match self {
            Self::Structured(d) => Ok(NativeAdapter::Structured(structured_leaf::Adapter {
                descriptor: d, catalog: None, arguments: Vec::new(), tools: Tools { executable, arguments, environment },
            })),
            Self::Kiro => KiroAdapter::new(kiro::McpStdio {
                executable, arguments, environment,
            }).map(NativeAdapter::Kiro),
            Self::Cursor => CursorAdapter::new(cursor::McpStdio {
                executable, arguments, environment,
            }).map(NativeAdapter::Cursor),
            Self::GrokBuild => GrokAdapter::new(grok_build::McpStdio {
                executable, arguments, environment,
            }).map(NativeAdapter::GrokBuild),
            Self::Codex | Self::CodexAppServer => CodexAdapter::new(codex::McpStdio {
                executable, arguments, environment,
            }).map(NativeAdapter::Codex),
            Self::Pi => PiAdapter::new(pi::McpStdio {
                executable, arguments, environment,
            }).map(NativeAdapter::Pi),
            Self::Claude => ClaudeAdapter::new(claude::McpStdio {
                executable, arguments, environment,
            }).map(NativeAdapter::Claude),
            Self::Agy => AgyAdapter::new(agy::McpStdio {
                executable, arguments, environment,
            }).map(NativeAdapter::Agy),
        }
    }
}

pub(super) enum NativeAdapter {
    Kiro(KiroAdapter),
    Cursor(CursorAdapter),
    GrokBuild(GrokAdapter),
    Codex(CodexAdapter),
    Pi(PiAdapter),
    Claude(ClaudeAdapter),
    Agy(AgyAdapter),
    Structured(structured_leaf::Adapter),
}

impl NativeAdapter {
    pub fn with_launch_context(
        self,
        project: PathBuf,
        runtime: Option<NativeRuntime>,
    ) -> Result<Self, ContractError> {
        match self {
            Self::Structured(mut a) => {
                match runtime {
                    Some(NativeRuntime::Structured(i)) if i.catalog.provider.as_str() == a.descriptor.identity.id => a.catalog = Some(i.catalog),
                    None => (),
                    _ => return Err(ContractError::Mismatch("native runtime provider")),
                }
                Ok(Self::Structured(a))
            }
            // Kiro plans from the framework-resolved launch paths alone.
            Self::Kiro(adapter) if matches!(runtime, None | Some(NativeRuntime::Kiro(_))) => Ok(Self::Kiro(adapter)),
            Self::Kiro(_) => Err(ContractError::Mismatch("native runtime provider")),
            Self::Cursor(adapter) => {
                let adapter = adapter.with_project(project)?;
                Ok(Self::Cursor(match runtime {
                    Some(NativeRuntime::Cursor(runtime)) => adapter.with_runtime(runtime),
                    Some(_) => return Err(ContractError::Mismatch("native runtime provider")),
                    None => adapter,
                }))
            }
            Self::GrokBuild(adapter) => {
                let adapter = adapter.with_project(project)?;
                Ok(Self::GrokBuild(match runtime {
                    Some(NativeRuntime::GrokBuild(runtime)) => adapter.with_runtime(runtime),
                    Some(_) => return Err(ContractError::Mismatch("native runtime provider")),
                    None => adapter,
                }))
            }
            Self::Codex(adapter) => {
                Ok(Self::Codex(match runtime {
                    Some(NativeRuntime::Codex(runtime)) => adapter.with_runtime(runtime),
                    Some(_) => return Err(ContractError::Mismatch("native runtime provider")),
                    None => adapter,
                }))
            }
            Self::Pi(adapter) => {
                let adapter = adapter.with_project(project)?;
                Ok(Self::Pi(match runtime {
                    Some(NativeRuntime::Pi(runtime)) => adapter.with_runtime(runtime),
                    Some(_) => return Err(ContractError::Mismatch("native runtime provider")),
                    None => adapter,
                }))
            }
            Self::Claude(adapter) => {
                let adapter = adapter.with_project(project)?;
                Ok(Self::Claude(match runtime {
                    Some(NativeRuntime::Claude(runtime)) => adapter.with_runtime(runtime),
                    Some(_) => return Err(ContractError::Mismatch("native runtime provider")),
                    None => adapter,
                }))
            }
            Self::Agy(adapter) => {
                let adapter = adapter.with_project(project)?;
                Ok(Self::Agy(match runtime {
                    Some(NativeRuntime::Agy(runtime)) => adapter.with_runtime(runtime),
                    Some(_) => return Err(ContractError::Mismatch("native runtime provider")),
                    None => adapter,
                }))
            }
        }
    }

    pub fn hooks(&self) -> ProviderHooks<'_> {
        match self {
            Self::Kiro(adapter) => adapter.hooks(),
            Self::Cursor(adapter) => adapter.hooks(),
            Self::GrokBuild(adapter) => adapter.hooks(),
            Self::Codex(adapter) => adapter.hooks(),
            Self::Pi(adapter) => adapter.hooks(),
            Self::Claude(adapter) => adapter.hooks(),
            Self::Agy(adapter) => adapter.hooks(),
            Self::Structured(adapter) => adapter.hooks(),
        }
    }

    pub fn plan(&self, request: &ResolvedLaunch) -> Result<LaunchPlan, ContractError> {
        match self {
            Self::Kiro(adapter) => adapter.plan(request),
            Self::Cursor(adapter) => adapter.plan(request),
            Self::GrokBuild(adapter) => adapter.plan(request),
            Self::Codex(adapter) => adapter.plan(request),
            Self::Pi(adapter) => adapter.plan(request),
            Self::Claude(adapter) => adapter.plan(request),
            Self::Agy(adapter) => adapter.plan(request),
            Self::Structured(adapter) => adapter.plan(request),
        }
    }
}

// The lifecycle re-plans via the hook. Both paths must see the same snapshot.
pub(super) struct LaunchAdapter {
    leaf: NativeAdapter,
    arguments: Vec<String>,
}

impl LaunchAdapter {
    pub fn new(leaf: NativeAdapter, extras: crate::native_args::Extras) -> Result<Self, ContractError> {
        let mut arguments = extras.arguments;
        let leaf = match (leaf, extras.agent) {
            (NativeAdapter::Agy(adapter), Some(source)) => NativeAdapter::Agy(adapter.with_agent(source)?),
            (_, Some(_)) => return Err(ContractError::Mismatch("agy agent provider")),
            (NativeAdapter::Structured(mut adapter), None) => {
                adapter.arguments = std::mem::take(&mut arguments);
                NativeAdapter::Structured(adapter)
            }
            (leaf, None) => leaf,
        };
        Ok(Self { leaf, arguments })
    }

    pub fn hooks(&self) -> ProviderHooks<'_> {
        ProviderHooks { plan: HookBinding::Bound(self), ..self.leaf.hooks() }
    }
}

impl PlanHook for LaunchAdapter {
    fn plan(&self, request: &ResolvedLaunch) -> Result<LaunchPlan, ContractError> {
        let mut plan = self.leaf.plan(request)?;
        plan.arguments.extend(self.arguments.iter().map(std::ffi::OsString::from));
        Ok(plan)
    }
}

pub(super) fn provider(key: &str) -> Result<NativeProvider, ContractError> {
    let descriptor = descriptor(key).ok_or(ContractError::Invalid("unregistered contract provider"))?;
    match descriptor.identity.id {
        "kiro" => Ok(NativeProvider::Kiro),
        "cursor" => Ok(NativeProvider::Cursor),
        "grok_build" => Ok(NativeProvider::GrokBuild),
        "codex_tui" => Ok(NativeProvider::Codex),
        codex::APP_SERVER=>Ok(NativeProvider::CodexAppServer),
        "pi_tui" => Ok(NativeProvider::Pi),
        "claude_tui" => Ok(NativeProvider::Claude),
        agy::ID => Ok(NativeProvider::Agy),
        id => providers::structured_leaf(id).map(|leaf| NativeProvider::Structured(&leaf.descriptor))
            .ok_or(ContractError::Invalid("contract provider dispatcher")),
    }
}

pub(crate) fn descriptors() -> &'static [&'static ProviderDescriptor] {
    static ALL: std::sync::LazyLock<Vec<&ProviderDescriptor>> = std::sync::LazyLock::new(|| {
        DESCRIPTORS.iter().copied().chain(providers::STRUCTURED.iter().map(|leaf| &leaf.descriptor)).collect()
    });
    &ALL
}

pub fn descriptor(key: &str) -> Option<&'static ProviderDescriptor> {
    descriptors().iter().copied().find(|descriptor| {
        descriptor.identity.id == key || descriptor.identity.aliases.contains(&key)
    })
}

/// Compare exact runtime aliases without adopting declaration-only transitions.
pub fn same_provider(left: &str, right: &str) -> bool {
    left == right || descriptor(left).zip(descriptor(right))
        .is_some_and(|(left, right)| left.identity.id == right.identity.id)
}

/// The leaf a role document or CLI value selects: a canonical contract key,
/// runtime alias or transition name (Cursor, Codex). No flag is needed;
/// `contract_runtime: true` is accepted but selects nothing extra.
pub fn declared(key: &str) -> Option<&'static ProviderDescriptor> {
    TRANSITION.iter().find(|(retired, _)| *retired == key)
        .map(|(_, descriptor)| *descriptor)
        .or_else(|| descriptor(key))
}

/// Generated roles declare Codex, Grok Build and Antigravity by public command.
pub fn public_name(descriptor: &ProviderDescriptor) -> &'static str {
    match descriptor.identity.id {
        "codex_tui" => "codex",
        id => seat_label(id),
    }
}

/// Seat projections keep existing keys except for the public display labels.
pub(super) fn seat_label(id: &str) -> &str {
    match id {
        "grok_build" => "grok",
        agy::ID => "agy",
        id => id,
    }
}

/// Recognize a misspelled/case-modified contract declaration so it can fail
/// explicitly instead of accidentally selecting a legacy default provider.
pub fn recognizes(key: &str) -> bool {
    let key = key.trim();
    TRANSITION.iter().any(|(retired, _)| retired.eq_ignore_ascii_case(key))
        || descriptors().iter().any(|descriptor| {
            descriptor.identity.id.eq_ignore_ascii_case(key)
                || descriptor
                    .identity
                    .aliases
                    .iter()
                    .any(|alias| alias.eq_ignore_ascii_case(key))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use team_agent_contract::contract::{descriptor::PromptCarrier, types::Support};

    #[test]
    fn claude_native_argv_prompt_keeps_first_business_tool_bootstrap() {
        assert_eq!(provider("claude_tui").unwrap(), NativeProvider::Claude);
        assert_eq!(CLAUDE_DESCRIPTOR.prompt.carrier, Support::Supported(PromptCarrier::Argv));
        assert!(CLAUDE_DESCRIPTOR.workspace.shared_cwd);
        assert!(NativeProvider::Claude.uses_tool_roundtrips());
    }

    #[test]
    fn canonical_cursor_does_not_reclassify_legacy_names() {
        assert_eq!(provider("cursor").unwrap(), NativeProvider::Cursor);
        assert_eq!(provider("kiro").unwrap(), NativeProvider::Kiro);
        // Claude Code and Pi names keep their legacy runtimes: no leaf, no recognition.
        for legacy in ["pi", "claude", "claude_code", "claude-code"] {
            assert!(descriptor(legacy).is_none(), "{legacy}");
            assert!(declared(legacy).is_none(), "{legacy}");
            assert!(!recognizes(legacy), "{legacy}");
            assert!(provider(legacy).is_err(), "{legacy}");
        }
        // Every Cursor name declares the leaf; a persisted legacy row is never reclassified.
        for name in ["cursor", "cursor_agent", "cursor-agent", "agent"] {
            assert_eq!(declared(name).unwrap().identity.id, "cursor");
        }
        for legacy in ["cursor_agent", "cursor-agent", "agent"] {
            assert!(descriptor(legacy).is_none());
            assert!(provider(legacy).is_err());
        }
        assert!(recognizes(" Cursor_Agent "));
        assert!(declared("Cursor_Agent").is_none());
        assert_eq!(provider("grok_build").unwrap(), NativeProvider::GrokBuild);
        assert!(recognizes(" Grok_Build "));
        assert!(descriptor("Grok_Build").is_none());
        assert_eq!(GROK_BUILD_DESCRIPTOR.identity.aliases, &["grok"]);
        assert!(recognizes(" Cursor "));
        assert!(descriptor("Cursor").is_none());
        for descriptor in descriptors() {
            assert_eq!(provider(descriptor.identity.id).unwrap().descriptor(), *descriptor);
        }
    }

    #[test]
    fn every_public_codex_name_selects_the_leaf_and_a_legacy_row_is_never_reclassified() {
        assert_eq!(CODEX_DESCRIPTOR.identity.id, "codex_tui");
        assert_eq!(CODEX_DESCRIPTOR.identity.binary, "codex");
        assert_eq!(provider("codex_tui").unwrap(), NativeProvider::Codex);
        assert_eq!(declared("codex_tui"), Some(&CODEX_DESCRIPTOR));
        // Every public Codex name declares the leaf without opt-in; a persisted
        // legacy `codex` row keeps its key and is never reclassified.
        for name in ["codex", "codex_cli", "codex-cli"] {
            assert_eq!(declared(name), Some(&CODEX_DESCRIPTOR), "{name}");
            assert!(recognizes(name), "{name}");
            assert!(descriptor(name).is_none(), "{name}");
            assert!(provider(name).is_err(), "{name}");
        }
        for spelling in [" Codex ", "CODEX", "Codex_CLI"] {
            assert!(recognizes(spelling), "{spelling:?}");
        }
        // A case variant is recognized (to fail explicitly), never selected.
        assert!(declared("Codex").is_none());
        assert_eq!(public_name(&CODEX_DESCRIPTOR), "codex");
        assert_eq!(declared(public_name(&CODEX_DESCRIPTOR)), Some(&CODEX_DESCRIPTOR));
        assert!(declared("claude").is_none());
        assert!(declared("pi").is_none());
        assert_eq!(public_name(&CURSOR_DESCRIPTOR), "cursor");
        assert_eq!(declared("grok_build"), Some(&GROK_BUILD_DESCRIPTOR));
        let mut identity = InstanceIdentity {
            scope: team_agent_contract::contract::types::ScopeId::new("scope").unwrap(),
            seat: team_agent_contract::contract::types::SeatId::new("worker").unwrap(),
            instance: team_agent_contract::contract::types::InstanceId::new("instance").unwrap(),
            generation: team_agent_contract::contract::types::Generation(1),
        };
        let first = NativeProvider::Codex.server_key_for(&identity).unwrap();
        assert_eq!(first, codex::server_key(&identity));
        assert_ne!(first, grok_build::server_key(&identity));
        identity.generation = team_agent_contract::contract::types::Generation(2);
        assert_ne!(first, NativeProvider::Codex.server_key_for(&identity).unwrap());
        assert!(NativeProvider::Codex.startup().is_none());
        assert!(NativeProvider::Codex.session_panel().is_none());
        assert!(NativeProvider::Codex.uses_tool_roundtrips());
        let kinds: Vec<_> = NativeProvider::Codex.controls().iter().map(|control| control.command).collect();
        assert_eq!(kinds, ["/exit"]);
    }

    #[test]
    fn bare_pi_keeps_its_legacy_meaning_and_canonical_key_selects_the_leaf() {
        use team_agent_contract::contract::types::{Generation, InstanceId, ScopeId, SeatId};
        assert_eq!(PI_DESCRIPTOR.identity.id, "pi_tui");
        assert_eq!(PI_DESCRIPTOR.identity.binary, "pi");
        assert_eq!(provider("pi_tui").unwrap(), NativeProvider::Pi);
        // The default role provider, the Pi leader and legacy state keep `pi`.
        assert!(descriptor("pi").is_none());
        assert!(provider("pi").is_err());
        assert!(declared("pi").is_none());
        assert_eq!(declared("pi_tui"), Some(&PI_DESCRIPTOR));
        for spelling in ["pi", " Pi ", "PI"] {
            assert!(!recognizes(spelling), "{spelling:?}");
        }
        assert!(declared("Pi").is_none());
        let mut identity = InstanceIdentity {
            scope: ScopeId::new("scope").unwrap(), seat: SeatId::new("worker").unwrap(),
            instance: InstanceId::new("instance").unwrap(), generation: Generation(1),
        };
        let first = NativeProvider::Pi.server_key_for(&identity).unwrap();
        assert_eq!(first, pi::server_key(&identity));
        assert_ne!(first, codex::server_key(&identity));
        // Pi rejects a tool name over 64 characters.
        assert!(format!("mcp__{first}__report_result").len() <= 64);
        identity.generation = Generation(2);
        assert_ne!(first, NativeProvider::Pi.server_key_for(&identity).unwrap());
        assert!(NativeProvider::Pi.startup().is_none());
        assert!(NativeProvider::Pi.session_panel().is_none());
        assert!(NativeProvider::Pi.uses_tool_roundtrips());
        let kinds: Vec<_> = NativeProvider::Pi.controls().iter().map(|control| control.command).collect();
        assert_eq!(kinds, ["/session", "/quit"]);
    }

    #[test]
    fn grok_server_key_is_generation_bound_and_has_no_inspector_fallback() {
        use team_agent_contract::contract::types::{Generation, InstanceId, ScopeId, SeatId};
        // The public command is also an exact runtime alias, including persisted rows.
        assert_eq!(declared("grok"), Some(&GROK_BUILD_DESCRIPTOR));
        assert!(recognizes(" Grok "));
        assert!(declared("Grok").is_none());
        assert_eq!(descriptor("grok"), Some(&GROK_BUILD_DESCRIPTOR));
        assert_eq!(provider("grok").unwrap(), NativeProvider::GrokBuild);
        assert!(same_provider("grok", "grok_build"));
        assert!(same_provider("grok_build", "grok"));
        assert!(!same_provider("Grok", "grok_build"));
        assert_eq!(public_name(&GROK_BUILD_DESCRIPTOR), "grok");
        let mut identity = InstanceIdentity {
            scope: ScopeId::new("scope").unwrap(), seat: SeatId::new("worker").unwrap(),
            instance: InstanceId::new("instance").unwrap(), generation: Generation(1),
        };
        let first = NativeProvider::GrokBuild.server_key_for(&identity).unwrap();
        assert_eq!(first, grok_build::server_key(&identity));
        identity.generation = Generation(2);
        assert_ne!(first, NativeProvider::GrokBuild.server_key_for(&identity).unwrap());
        assert!(NativeProvider::GrokBuild.server_key().is_err());
        assert!(NativeProvider::GrokBuild.startup().is_some());
        assert!(NativeProvider::GrokBuild.session_panel().is_some());
        assert!(NativeProvider::GrokBuild.uses_tool_roundtrips());
    }

    #[test]
    fn cursor_has_no_kiro_control_or_tool_inspector_fallback() {
        assert!(NativeProvider::Cursor.controls().is_empty());
        assert_eq!(NativeProvider::Cursor.server_key().unwrap(), "team");
        assert!(NativeProvider::Cursor.uses_tool_roundtrips());
        assert!(!NativeProvider::Kiro.uses_tool_roundtrips());
        assert!(!NativeProvider::Kiro.controls().is_empty());
    }
}
