//! Sender identity captured by the current CLI/MCP authority boundary.

use crate::model::ids::AgentId;

/// 发件目标:单 target / 广播 `*` / 扇出 list (`send.py:36` `target: str|list[str]|None`)。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MessageTarget {
    /// 单 agent / pane target。
    Single(String),
    /// `"*"` 广播全队。
    Broadcast,
    /// 扇出到显式 list。
    Fanout(Vec<String>),
}

/// Sender identity captured from a framework-owned runtime context.
///
/// Public CLI/MCP inputs never construct this value from a caller-supplied
/// string. The wrapper keeps that trust boundary visible throughout delivery
/// instead of degrading the identity back to an untyped option field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustedSender {
    agent_id: AgentId,
    full_name: Option<String>,
    seat: Option<(std::path::PathBuf, String)>,
}

impl TrustedSender {
    pub fn from_runtime_identity_with_source(
        agent_id: AgentId,
        workspace: impl std::fmt::Display,
        team: &str,
    ) -> Self {
        let full_name = format!("{}::{}/{}", workspace, team, agent_id.as_str());
        Self {
            agent_id,
            full_name: Some(full_name),
            seat: None,
        }
    }

    pub(crate) fn seat(agent: &str, workspace: &std::path::Path, team: &str) -> Self {
        let mut sender = Self::from_runtime_identity_with_source(AgentId::new(agent), workspace.display(), team);
        sender.seat = Some((workspace.to_owned(), team.to_owned()));
        sender
    }

    pub(crate) fn seat_scope(&self) -> Option<(&std::path::Path, &str)> {
        self.seat.as_ref().map(|(workspace, team)| (workspace.as_path(), team.as_str()))
    }

    pub fn operator() -> Self {
        Self {
            agent_id: AgentId::new("operator"),
            full_name: None,
            seat: None,
        }
    }

    pub fn as_str(&self) -> &str {
        self.agent_id.as_str()
    }

    pub fn display_name(&self) -> &str {
        self.full_name.as_deref().unwrap_or_else(|| self.as_str())
    }
}

impl serde::Serialize for TrustedSender {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(self.display_name())
    }
}
