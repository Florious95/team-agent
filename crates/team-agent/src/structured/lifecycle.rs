//! Drain requires a single-use, generation-local capability. No client-supplied
//! path, pid or choice of abort policy is trusted.
use super::{
    identity::{self, Stamp, Target},
    Result, INVALID,
};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Action {
    Freeze,
    Thaw,
    Stop,
    Discard,
    Retire,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Ticket {
    v: u8,
    target: Target,
    rid: String,
    action: Action,
}

pub(super) struct Intent {
    path: PathBuf,
    stamp: Stamp,
}

impl Intent {
    fn path(target: &Target, rid: &str) -> Result<PathBuf> {
        if rid.len() != 32 || !rid.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(INVALID.into());
        }
        Ok(target.scope.marker.dir()?.join(format!("drain-{rid}")))
    }
    pub fn publish(target: &Target, rid: &str, action: Action) -> Result<Self> {
        let path = Self::path(target, rid)?;
        let stamp = identity::create(
            &path,
            &Ticket {
                v: 1,
                target: target.clone(),
                rid: rid.into(),
                action,
            },
        )?;
        Ok(Self { path, stamp })
    }
    pub fn consume(target: &Target, rid: &str) -> Result<Action> {
        let path = Self::path(target, rid)?;
        let (ticket, stamp) = identity::load::<Ticket>(&path)?;
        if ticket.v != 1
            || ticket.target != *target
            || ticket.rid != rid
            || !identity::remove(&path, stamp)
        {
            return Err(INVALID.into());
        }
        Ok(ticket.action)
    }
}

impl Drop for Intent {
    fn drop(&mut self) {
        identity::remove(&self.path, self.stamp);
    }
}
