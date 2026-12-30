//! Resolution stops at the first failed check. Only a fresh capture
//! exposes the stage to a tool call. Other entries retain their CLI errors.
use super::CONFLICT;

#[derive(Clone, Copy, Debug)]
pub(crate) enum Stage {
    Terminal,
    #[cfg(unix)]
    ForegroundPi,
    ProcessIdentity,
    SessionOwner,
    #[cfg(unix)]
    SeatRecord,
}

impl Stage {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Terminal => "terminal",
            #[cfg(unix)]
            Self::ForegroundPi => "foreground Pi",
            Self::ProcessIdentity => "process identity",
            Self::SessionOwner => "session owner",
            #[cfg(unix)]
            Self::SeatRecord => "seat record",
        }
    }
}

#[derive(Debug)]
pub(super) enum Failure {
    Conflict,
    ProviderUnresolved,
    Unverified(Stage),
    Unreadable,
}

impl From<Failure> for &'static str {
    fn from(failure: Failure) -> Self {
        match failure {
            Failure::ProviderUnresolved => "provider_unresolved",
            _ => CONFLICT,
        }
    }
}

#[derive(Clone, Copy, serde::Serialize, serde::Deserialize)]
pub(crate) enum CaptureFailure {
    Conflict,
    Missing,
    Ambiguous,
    Unreadable,
    // Only the four original values can cross the server/worker boundary.
    #[serde(skip)]
    Unverified(Stage),
}

impl From<Failure> for CaptureFailure {
    fn from(failure: Failure) -> Self {
        match failure {
            Failure::Conflict | Failure::ProviderUnresolved => Self::Conflict,
            Failure::Unverified(stage) => Self::Unverified(stage),
            Failure::Unreadable => Self::Unreadable,
        }
    }
}
