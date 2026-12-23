//! Recheck only the captured team. Never rediscover a caller or choose
//! a new foreground team on an established connection.
use super::{ancestors, same_path, Binding, Caller, Path, Value};

impl Binding {
    pub(crate) fn thread_matches(&self, meta: &Value) -> bool {
        self.codex_thread
            .as_deref()
            .is_none_or(|thread| self.agent == "leader" && meta["threadId"] == thread)
    }

    fn team_record<'a>(&self, state: &'a Value) -> Option<&'a Value> {
        match state["teams"].as_object() {
            Some(teams) if !teams.is_empty() => teams.get(&self.team),
            _ if crate::state::projection::team_state_key(state) == self.team => Some(state),
            _ => None,
        }
    }

    pub fn is_current(&self, workspace: &Path, state: &Value) -> bool {
        let Some(team) = self.team_record(state) else {
            return false;
        };
        #[cfg(unix)]
        {
            let row = if self.agent == "leader" {
                super::pi::leader(team).0
            } else {
                &team["agents"][&self.agent]
            };
            if row.get("pi_occupant").is_none()
                && crate::direct_delivery::pi_pane::is_pi(row)
                && !crate::structured::managed(row)
            {
                return self.migrate_pi(workspace, team, row).is_some_and(|fresh| {
                    self.team_record(&fresh)
                        .is_some_and(|team| self.matches_team(workspace, team))
                });
            }
        }
        self.matches_team(workspace, team)
    }

    fn matches_team(&self, workspace: &Path, team: &Value) -> bool {
        let mut current = Caller {
            rechecking: true,
            ..Caller::default()
        };
        team["workspace"]
            .as_str()
            .is_none_or(|path| same_path(workspace, path))
            && current.match_team(&self.team, team, &ancestors()).is_ok()
            && current.tool_binding().as_ref() == Some(self)
    }

    // A pre-upgrade MCP server never ran Pi capture. Verify its receipt
    // against the observed caller before letting bind update the seat.
    #[cfg(unix)]
    fn migrate_pi(&self, workspace: &Path, team: &Value, row: &Value) -> Option<Value> {
        use super::{env_pane, locate_terminal, same_endpoint};
        use crate::direct_delivery::{pi_pane, Directory};
        use std::time::{Duration, Instant};

        if team["status"] == "shutdown" {
            return None;
        }
        let chain = ancestors();
        let (socket, pane) = locate_terminal(&env_pane()?, &chain)?;
        let d = Directory {
            workspace: workspace.to_owned(),
            team: Some(self.team.clone()),
            state: team.clone(),
        };
        let e = d.endpoint(&self.agent).ok()?;
        if row["pane_id"] != pane.pane_id.as_str()
            || e.pane_id != pane.pane_id.as_str()
            || !same_endpoint(&e.socket, &socket)
        {
            return None;
        }
        let pi = pi_pane::observe(&e, Instant::now() + Duration::from_secs(3)).ok()?;
        let mut preview = team.clone();
        let target = if self.agent != "leader" {
            &mut preview["agents"][&self.agent]
        } else if team.get("leader_receiver").is_some() {
            &mut preview["leader_receiver"]
        } else {
            &mut preview["leader"]
        };
        pi.stamp(target, pi.caller(&chain).ok()?);
        if target["pane_pid"] != row["pane_pid"]
            || target["pane_birth_identity"] != row["pane_birth_identity"]
            || !self.matches_team(workspace, &preview)
        {
            return None;
        }
        pi.bind(&d, &e, Some(&chain)).ok()?;
        super::read_state(workspace).ok()
    }
}
