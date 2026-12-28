//! Human command catalog: help, spelling suggestions, and public dispatch guards.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CommandTier {
    Core,
    Guided,
    Secondary,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CommandKind {
    Dispatch(DispatchKind),
    LeaderPassthrough { provider: &'static str },
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DispatchKind {
    Start,
    Stop,
    Team,
    Agent,
    Send,
    Schedule,
    Migrate,
    Status,
    Models,
    KiroLeader,
    Inbox,
    Locate,
    Restart,
    AddAgent,
    StartAgent,
    StopAgent,
    ResetAgent,
    CloneAgent,
    ForkAgent,
    RemoveAgent,
    Leaders,
    Doctor,
    Approvals,
    Route,
    LeaderRole,
    Profile,
    InstallSkill,
    Node,
    ClaimLeader,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PreparedCommand {
    Send, Locate, Migrate, Schedule, Status, Restart,
    StopAgent, ResetAgent, CloneAgent, ForkAgent, RemoveAgent, ClaimLeader,
    Approvals, Inbox, Doctor, Leaders, Models, Kiro, InstallSkill, Profile,
    Machine(MachineCommand),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MachineCommand { Wait, AttachAppServerLeader }

impl MachineCommand {
    pub(crate) fn parse(command: &str) -> Option<Self> {
        match command {
            "wait" => Some(Self::Wait),
            "attach-app-server-leader" => Some(Self::AttachAppServerLeader),
            _ => None,
        }
    }
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct CommandSpec {
    pub(crate) name: &'static str,
    pub(crate) tier: CommandTier,
    pub(crate) kind: CommandKind,
    pub(crate) summary: &'static str,
    pub(crate) usage: &'static str,
    pub(crate) default_help: bool,
    pub(crate) command_help: bool,
    pub(crate) suggestion_index: bool,
    pub(crate) sunset: Option<&'static str>,
    pub(crate) action: Option<&'static str>,
}

// Only human operations belong here. Compatibility commands are private in emit.rs.
#[rustfmt::skip]
pub(crate) const COMMAND_SPECS: &[CommandSpec] = &[
    CommandSpec { name: "node", tier: CommandTier::Core, kind: CommandKind::Dispatch(DispatchKind::Node), summary: "Register SSH hosts to run Team Agent commands on", usage: "team-agent node <add NAME SSH_TARGET [--workspace REMOTE_DIR]|list|remove NAME> [--json]", default_help: true, command_help: true, suggestion_index: true, sunset: None, action: None },
    CommandSpec { name: "start", tier: CommandTier::Core, kind: CommandKind::Dispatch(DispatchKind::Start), summary: "Start a team or configure an agent’s role without sending a task", usage: "team-agent start [AGENT [ROLE_DEFINITION...]|./TEAMDIR] [--from TEAMDIR] [--fresh-roster] [--workspace PATH] [--team NAME] [--provider PROVIDER] [--model MODEL] [--effort EFFORT] [--cli-args JSON] [--role-file PATH] [--role ROLE_DEFINITION] [--session preserve|auto|fresh] [--dry-run] [--json] [--node NAME]", default_help: true, command_help: true, suggestion_index: true, sunset: None, action: None },
    CommandSpec { name: "stop", tier: CommandTier::Core, kind: CommandKind::Dispatch(DispatchKind::Stop), summary: "Stop the selected team or one agent, retaining session associations", usage: "team-agent stop [AGENT] [--workspace PATH] [--team KEY] [--json] [--node NAME]", default_help: true, command_help: true, suggestion_index: true, sunset: None, action: None },
    CommandSpec { name: "team", tier: CommandTier::Core, kind: CommandKind::Dispatch(DispatchKind::Team), summary: "Explicit team start, stop, restart or status", usage: "team-agent team <start|stop|restart|status> [OPTIONS] [--node NAME]", default_help: true, command_help: true, suggestion_index: true, sunset: None, action: None },
    CommandSpec { name: "agent", tier: CommandTier::Core, kind: CommandKind::Dispatch(DispatchKind::Agent), summary: "Explicit agent lifecycle operations", usage: "team-agent agent <start|stop|restart|add|remove|reset|clone|fork> AGENT [OPTIONS] [--node NAME]", default_help: true, command_help: true, suggestion_index: true, sunset: None, action: None },
    CommandSpec { name: "send", tier: CommandTier::Core, kind: CommandKind::Dispatch(DispatchKind::Send), summary: "Send a task to a specified agent", usage: "team-agent send <agent> (MESSAGE... | --file PATH | --stdin) [--workspace WORKSPACE] [--team TEAM] [--mailbox|--bare] [--task ID [--report-status STATUS,...]] [--detail] [--json] [--node NAME]", default_help: true, command_help: true, suggestion_index: true, sunset: Some("a future compatibility release"), action: Some("Use team-agent send <agent> 'task message'; select scope with --workspace and --team") },
    CommandSpec { name: "migrate", tier: CommandTier::Secondary, kind: CommandKind::Dispatch(DispatchKind::Migrate), summary: "Explicitly import M3 native authority into file projections", usage: "team-agent migrate --team TEAM [--workspace PATH] [--json] [--node NAME]", default_help: false, command_help: true, suggestion_index: true, sunset: None, action: None },
    CommandSpec { name: "schedule", tier: CommandTier::Core, kind: CommandKind::Dispatch(DispatchKind::Schedule), summary: "Add, list or cancel durable leader reminders (durations: ms/s/m/h/d)", usage: "team-agent schedule add (--in DURATION | --every DURATION) --text MESSAGE [--workspace PATH] [--team KEY] [--json]\n       team-agent schedule list [--workspace PATH] [--team KEY] [--json]\n       team-agent schedule cancel sched_<hex> [--workspace PATH] [--team KEY] [--json] [--node NAME]", default_help: true, command_help: true, suggestion_index: true, sunset: None, action: None },
    CommandSpec { name: "status", tier: CommandTier::Core, kind: CommandKind::Dispatch(DispatchKind::Status), summary: "Check agent status without reading conversation content", usage: "team-agent status [<agent>] [--workspace WORKSPACE] [--team TEAM] [--json] [--summary|--detail] [--node NAME]", default_help: true, command_help: true, suggestion_index: true, sunset: None, action: None },
    CommandSpec { name: "models", tier: CommandTier::Core, kind: CommandKind::Dispatch(DispatchKind::Models), summary: "Discover model names supported by the native provider", usage: "team-agent models [--provider pi|cursor|codex|claude|claude_code|grok|kiro|agy] [QUERY|--search TEXT] [--json] [--node NAME]", default_help: true, command_help: true, suggestion_index: true, sunset: None, action: None },
    CommandSpec { name: "locate", tier: CommandTier::Core, kind: CommandKind::Dispatch(DispatchKind::Locate), summary: "List live endpoints from the read-only snapshot", usage: "team-agent locate [--workspace DIR] [--team NAME] [--search TEXT] [--all] [--json] [--node NAME]", default_help: true, command_help: true, suggestion_index: true, sunset: None, action: None },
    CommandSpec { name: "inbox", tier: CommandTier::Core, kind: CommandKind::Dispatch(DispatchKind::Inbox), summary: "Read agent replies", usage: "team-agent inbox <agent> [-n N|--limit N] [--workspace WORKSPACE] [--team TEAM] [--json]\n       team-agent inbox <agent> --after CURSOR [-n N] [--wait SECONDS] [--workspace WORKSPACE] [--team TEAM] --json [--node NAME]", default_help: true, command_help: true, suggestion_index: true, sunset: None, action: None },
    CommandSpec { name: "restart", tier: CommandTier::Core, kind: CommandKind::Dispatch(DispatchKind::Restart), summary: "Restart one agent, or use the frozen bare/path team bridge", usage: "team-agent restart [AGENT|./WORKSPACE] [--workspace WORKSPACE] [--team TEAM] [--session auto|preserve] [--dry-run] [--allow-fresh] [--session-converge-deadline SECONDS] [--json] [--detail] [--node NAME]", default_help: true, command_help: true, suggestion_index: true, sunset: None, action: None },
    CommandSpec { name: "add-agent", tier: CommandTier::Core, kind: CommandKind::Dispatch(DispatchKind::AddAgent), summary: "Alias of start AGENT; define the agent’s role without sending a task", usage: "team-agent add-agent <agent> [ROLE_DEFINITION...] [--cli-args JSON] [--role-file PATH] [--provider TOOL] [--model MODEL] [--effort LEVEL] [--bypass true|false] [--role ROLE_DEFINITION] [--profile NAME] [--workspace WORKSPACE] [--team TEAM] [--json]", default_help: false, command_help: true, suggestion_index: false, sunset: None, action: None },
    CommandSpec { name: "start-agent", tier: CommandTier::Core, kind: CommandKind::Dispatch(DispatchKind::StartAgent), summary: "Alias of start AGENT; define the agent’s role without sending a task", usage: "team-agent start-agent <agent> [ROLE_DEFINITION...] [--provider TOOL] [--model MODEL] [--effort LEVEL] [--bypass true|false] [--cli-args JSON] [--role-file PATH] [--role ROLE_DEFINITION] [--profile NAME] [--workspace WORKSPACE] [--team TEAM] [--allow-fresh] [--json]", default_help: false, command_help: true, suggestion_index: false, sunset: None, action: None },
    CommandSpec { name: "stop-agent", tier: CommandTier::Core, kind: CommandKind::Dispatch(DispatchKind::StopAgent), summary: "Compatibility: stop an agent; prefer stop AGENT", usage: "team-agent stop-agent <agent> [--workspace WORKSPACE] [--team TEAM] [--json]", default_help: false, command_help: true, suggestion_index: false, sunset: None, action: None },
    CommandSpec { name: "reset-agent", tier: CommandTier::Core, kind: CommandKind::Dispatch(DispatchKind::ResetAgent), summary: "Compatibility: discard session only with approval; prefer agent reset", usage: "team-agent agent reset <agent> --discard-session [--workspace WORKSPACE] [--team TEAM] [--json]", default_help: false, command_help: true, suggestion_index: false, sunset: None, action: None },
    CommandSpec { name: "clone-agent", tier: CommandTier::Core, kind: CommandKind::Dispatch(DispatchKind::CloneAgent), summary: "Compatibility: copy agent configuration; prefer agent clone", usage: "team-agent agent clone <agent> --as NEW_AGENT [--label LABEL] [--workspace WORKSPACE] [--team TEAM] [--json]", default_help: false, command_help: true, suggestion_index: false, sunset: None, action: None },
    CommandSpec { name: "fork-agent", tier: CommandTier::Core, kind: CommandKind::Dispatch(DispatchKind::ForkAgent), summary: "Compatibility: admitted new-seat continuation; prefer agent fork", usage: "team-agent agent fork <agent> --as NEW_AGENT [--label LABEL] [--workspace WORKSPACE] [--team TEAM] [--json]", default_help: false, command_help: true, suggestion_index: false, sunset: None, action: None },
    CommandSpec { name: "remove-agent", tier: CommandTier::Core, kind: CommandKind::Dispatch(DispatchKind::RemoveAgent), summary: "Compatibility: confirmed removal; prefer agent remove", usage: "team-agent agent remove <agent> --confirm [--workspace WORKSPACE] [--team TEAM] [--from-spec] [--force] [--json]", default_help: false, command_help: true, suggestion_index: false, sunset: None, action: None },
    CommandSpec { name: "leaders", tier: CommandTier::Core, kind: CommandKind::Dispatch(DispatchKind::Leaders), summary: "List local leaders and their team scopes", usage: "team-agent leaders [--workspace PATH|-w PATH] [QUERY|--search TEXT] [--all|--stale] [--json] | --prune [--dry-run] [--json] [--node NAME]", default_help: true, command_help: true, suggestion_index: true, sunset: None, action: None },
    CommandSpec { name: "doctor", tier: CommandTier::Core, kind: CommandKind::Dispatch(DispatchKind::Doctor), summary: "Diagnose a team and suggest recovery; read-only by default", usage: "team-agent doctor [SPEC] [--workspace WORKSPACE] [--team TEAM] [--comms] [--gate orphans|comms] [--fix] [--fix-schema] [--cleanup-orphans] [--confirm] [--json] [--node NAME]", default_help: true, command_help: true, suggestion_index: true, sunset: None, action: None },
    CommandSpec { name: "approvals", tier: CommandTier::Core, kind: CommandKind::Dispatch(DispatchKind::Approvals), summary: "List pending agent approvals", usage: "team-agent approvals [<agent>] [--workspace WORKSPACE] [--team TEAM] [--json] [--node NAME]", default_help: true, command_help: true, suggestion_index: true, sunset: None, action: None },
    CommandSpec { name: "route", tier: CommandTier::Core, kind: CommandKind::Dispatch(DispatchKind::Route), summary: "Configure additional provider launch arguments", usage: "team-agent route [status|enable|disable|show [TOOL]|set TOOL -- ARG...|add TOOL -- ARG...|clear TOOL] [--json]", default_help: true, command_help: true, suggestion_index: true, sunset: None, action: None },
    CommandSpec { name: "leader-role", tier: CommandTier::Core, kind: CommandKind::Dispatch(DispatchKind::LeaderRole), summary: "Persist supplemental role instructions for new Leaders only", usage: "team-agent leader-role [show|set|append|clear] [--json] [--file PATH | -- TEXT]", default_help: true, command_help: true, suggestion_index: true, sunset: None, action: None },
    CommandSpec { name: "profile", tier: CommandTier::Core, kind: CommandKind::Dispatch(DispatchKind::Profile), summary: "Manage authentication and proxy profiles", usage: "team-agent profile init|doctor|show NAME [--workspace WORKSPACE] [--team TEAM] [--auth-mode MODE] [--proxy-mode direct|inherit] [--json] [--node NAME]", default_help: true, command_help: true, suggestion_index: true, sunset: None, action: None },
    CommandSpec { name: "install-skill", tier: CommandTier::Core, kind: CommandKind::Dispatch(DispatchKind::InstallSkill), summary: "Optionally install an existing public operation skill", usage: "team-agent install-skill (--source DIR|--uninstall) [--target codex|claude|copilot|all] [--dest DIR] [--dry-run] [--json]", default_help: true, command_help: true, suggestion_index: true, sunset: None, action: None },
    CommandSpec { name: "claim-leader", tier: CommandTier::Guided, kind: CommandKind::Dispatch(DispatchKind::ClaimLeader), summary: "Register the current terminal as leader only when diagnosis recommends it", usage: "team-agent claim-leader [--workspace WORKSPACE] [--team TEAM] [--confirm] [--json] [--detail] [--node NAME]", default_help: true, command_help: true, suggestion_index: true, sunset: None, action: None },
    CommandSpec { name: "kiro", tier: CommandTier::Core, kind: CommandKind::Dispatch(DispatchKind::KiroLeader), summary: "Check Kiro leader launch admission (currently refused)", usage: "team-agent kiro [--json]", default_help: true, command_help: true, suggestion_index: true, sunset: None, action: None },
    CommandSpec { name: "pi", tier: CommandTier::Core, kind: CommandKind::LeaderPassthrough { provider: "pi" }, summary: "Open a leader session with Pi", usage: "team-agent pi [--attach-existing] [--confirm] [--attach-session SESSION] [--external-leader] [--allow-nested-attach] [--json] [-- TOOL_ARGS...]", default_help: true, command_help: true, suggestion_index: true, sunset: None, action: None },
    CommandSpec { name: "codex", tier: CommandTier::Core, kind: CommandKind::LeaderPassthrough { provider: "codex" }, summary: "Open a leader session with Codex", usage: "team-agent codex [--attach-existing] [--confirm] [--attach-session SESSION] [--external-leader] [--allow-nested-attach] [--json] [-- TOOL_ARGS...]", default_help: true, command_help: true, suggestion_index: true, sunset: None, action: None },
    CommandSpec { name: "claude", tier: CommandTier::Core, kind: CommandKind::LeaderPassthrough { provider: "claude" }, summary: "Open a leader session with Claude Code", usage: "team-agent claude [--attach-existing] [--confirm] [--attach-session SESSION] [--external-leader] [--allow-nested-attach] [--json] [-- TOOL_ARGS...]", default_help: true, command_help: true, suggestion_index: true, sunset: None, action: None },
    CommandSpec { name: "copilot", tier: CommandTier::Core, kind: CommandKind::LeaderPassthrough { provider: "copilot" }, summary: "Open a leader session with Copilot", usage: "team-agent copilot [--attach-existing] [--confirm] [--attach-session SESSION] [--external-leader] [--allow-nested-attach] [--json] [-- TOOL_ARGS...]", default_help: true, command_help: true, suggestion_index: true, sunset: None, action: None },
    CommandSpec { name: "grok", tier: CommandTier::Core, kind: CommandKind::LeaderPassthrough { provider: "grok" }, summary: "Open a leader session with Grok", usage: "team-agent grok [--attach-existing] [--confirm] [--attach-session SESSION] [--external-leader] [--allow-nested-attach] [--json] [-- TOOL_ARGS...]", default_help: true, command_help: true, suggestion_index: true, sunset: None, action: None },
    CommandSpec { name: "agy", tier: CommandTier::Core, kind: CommandKind::LeaderPassthrough { provider: "agy" }, summary: "Open a leader session with Antigravity", usage: "team-agent agy [--attach-existing] [--confirm] [--attach-session SESSION] [--external-leader] [--allow-nested-attach] [--json] [-- TOOL_ARGS...]", default_help: true, command_help: true, suggestion_index: true, sunset: None, action: None },
];

pub(crate) fn command_spec(name: &str) -> Option<&'static CommandSpec> {
    COMMAND_SPECS.iter().find(|spec| spec.name == name)
}
