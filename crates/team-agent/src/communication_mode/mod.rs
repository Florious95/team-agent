//!
//! Official communication modes shared by configuration and projection consumers.

/// The complete product-supported communication-mode catalog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommunicationMode {
    LeaderCentric,
    Orchestrated,
}

impl CommunicationMode {
    pub const ALL: &[Self] = &[Self::LeaderCentric, Self::Orchestrated];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LeaderCentric => "leader_centric",
            Self::Orchestrated => "orchestrated",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL
            .iter()
            .copied()
            .find(|mode| mode.as_str() == value)
    }

    pub fn runtime_contract(self, send: &str) -> String {
        // Both team operations share the provider's MCP namespace.
        let prefix = send.strip_suffix("send_message").unwrap_or("");
        let route = match self {
            Self::LeaderCentric => {
                format!("{send}(to='leader', content='...') (peers: to='<agent_id>' or '*'; optional: {prefix}get_team_status())")
            }
            Self::Orchestrated => {
                format!("{send}(content='...') on the task's declared channel (optional: {prefix}get_team_status())")
            }
        };
        format!("Terminal output is never delivered: before ending any actionable task or when blocked, report the outcome with {route}.")
    }

    pub(crate) fn worker_prompt_core(self, id: &str, role: &str, send: &str) -> String {
        let reporting = self.runtime_contract(send);
        format!(
            "You are Team Agent worker `{id}` (role `{role}`), a teammate in a persistent team, not a disposable sub-agent; teammates see and review your work. \
             {reporting} \
             Reply only to actionable requests or task messages, never to pure ACKs, and go silent only after reporting."
        )
    }
}

impl Default for CommunicationMode {
    fn default() -> Self {
        Self::LeaderCentric
    }
}
