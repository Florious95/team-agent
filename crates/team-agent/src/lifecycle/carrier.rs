//! A PID is an address, not a seat identity. These observations never authorize
//! signalling: callers must still prove pane/workspace ownership separately.
use crate::platform::process_table::ProcessRow;
use crate::transport::{PaneInfo, PaneLiveness, Transport};
use chrono::{DateTime, Duration, Utc};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CarrierState {
    Possible,
    Dead,
    Reused,
    Unknown,
}

impl CarrierState {
    pub(crate) fn gone(self) -> bool {
        matches!(self, Self::Dead | Self::Reused)
    }
}

pub(crate) struct CarrierObservation {
    pub(crate) state: CarrierState,
    pub(crate) birth: Option<String>,
    pub(crate) detail: String,
}

pub(crate) fn pane_pid(row: &Value) -> Option<u32> {
    row.get("pane_pid")
        .and_then(|value| value.as_u64().or_else(|| value.as_str()?.parse().ok()))
        .and_then(|pid| u32::try_from(pid).ok())
}

pub(crate) fn birth_identity(pid: u32) -> Option<String> {
    crate::platform::reaper::current_birth(pid)
}

/// Update the pair before the existing atomic state save.
/// Null birth means capture failed, not permission to use the legacy fallback.
pub(crate) fn record(row: &mut Map<String, Value>, pid: Option<u32>) {
    if let Some(pid) = pid {
        row.insert("pane_pid".into(), Value::from(pid));
        row.insert(
            "pane_birth_identity".into(),
            serde_json::json!(birth_identity(pid)),
        );
    } else {
        row.remove("pane_pid");
        row.remove("pane_birth_identity");
    }
}

/// Record when a verified pane was adopted without restamping an unchanged carrier.
pub(crate) fn adopt(row: &mut Map<String, Value>, pid: Option<u32>) {
    let previous = (row.get("pane_pid").cloned(), row.get("pane_birth_identity").cloned());
    record(row, pid);
    if previous.0.as_ref() != row.get("pane_pid") || previous.1.as_ref() != row.get("pane_birth_identity")
        || row.get("spawned_at").is_none_or(Value::is_null)
    {
        row.insert("spawned_at".into(), serde_json::json!(pid.map(|_| Utc::now().to_rfc3339())));
    }
}

/// For birthless caller records, a leader's attachment or claim can stand in for spawn.
pub(crate) fn legacy_pid_reused(row: &Value, pid: u32) -> bool {
    let time = ["spawned_at", "attached_at", "claimed_at"]
        .into_iter()
        .find_map(|key| row[key].as_str());
    time.is_some_and(|time| {
        let carrier = serde_json::json!({ "spawned_at": time });
        observe(&carrier, pid).state == CarrierState::Reused
    })
}

pub(crate) fn observe(row: &Value, pid: u32) -> CarrierObservation {
    let birth = (pid > 1).then(|| birth_identity(pid)).flatten();
    let boot = boot_time();
    let started = birth.as_deref().and_then(|birth| birth_time(birth, boot));
    let spawned = row
        .get("spawned_at")
        .and_then(Value::as_str)
        .and_then(|text| DateTime::parse_from_rfc3339(text).ok())
        .map(|time| time.with_timezone(&Utc));
    let (state, reason) = if pid <= 1 {
        (CarrierState::Unknown, "invalid carrier PID")
    } else if birth.is_none() && crate::platform::process::pid_has_exited(pid) {
        // No current occupant to protect, even when the recorded seat predates boot.
        (CarrierState::Dead, "recorded PID is dead")
    } else if boot.zip(spawned).is_some_and(|(boot, spawned)| boot > spawned) {
        (CarrierState::Reused, "host booted after the recorded spawn")
    } else if let Some(actual) = birth.as_deref() {
        // Other historical PID aliases do not share pane_pid's exact birth.
        if let Some(expected) = row
            .get("pane_birth_identity")
            .filter(|_| pane_pid(row) == Some(pid))
        {
            match expected.as_str() {
                Some(expected) if expected == actual => {
                    (CarrierState::Possible, "recorded birth matches")
                }
                Some(_) => (CarrierState::Reused, "recorded birth differs"),
                None => (CarrierState::Unknown, "recorded birth is unreadable"),
            }
        } else if let Some(spawned) = spawned {
            if started.is_some_and(|started| started > spawned + Duration::seconds(120)) {
                (
                    CarrierState::Reused,
                    "process birth is after the recorded spawn window",
                )
            } else if started.is_some_and(|started| started < spawned - Duration::seconds(5)) {
                (
                    CarrierState::Unknown,
                    "legacy process predates the recorded spawn window",
                )
            } else if boot.is_some() && started.is_some() {
                (
                    CarrierState::Possible,
                    "legacy birth is inside the spawn window",
                )
            } else {
                (
                    CarrierState::Unknown,
                    "process start or host boot time is unreadable",
                )
            }
        } else {
            (CarrierState::Unknown, "recorded spawn time is unreadable")
        }
    } else {
        (CarrierState::Unknown, "live process birth is unreadable")
    };
    CarrierObservation {
        state,
        detail: format!("pid={pid}; recorded_birth={}; current_birth={}; process_started_at={}; spawned_at={}; boot_time={}; {reason}",
            row.get("pane_birth_identity").map(Value::to_string).unwrap_or_else(|| "missing".into()),
            birth.as_deref().unwrap_or("unreadable"),
            started.map(|time| time.to_rfc3339()).unwrap_or_else(|| "unreadable".into()),
            row.get("spawned_at").and_then(Value::as_str).unwrap_or("missing"),
            boot.map(|time| time.to_rfc3339()).unwrap_or_else(|| "unreadable".into())),
        birth,
    }
}

fn carriers<'a>(
    state: &'a Value, team: &'a str, include_siblings: bool,
) -> impl Iterator<Item = (&'a str, &'a str, &'a Value, u32)> {
    let peers = state["teams"].as_object().filter(|_| include_siblings)
        .into_iter().flatten().map(move |(key, scope)| {
            (if scope["team_key"] == team { team } else { key.as_str() }, scope)
        });
    std::iter::once((team, state)).chain(peers).flat_map(|(key, scope)| {
        scope["agents"].as_object().into_iter().flatten().flat_map(move |(id, row)| {
            ["provider_pid", "process_id", "pid", "child_pid", "pane_pid"]
                .into_iter().filter_map(move |field| {
                    let value = row.get(field)?;
                    let pid = u32::try_from(value.as_u64().or_else(|| value.as_str()?.parse().ok())?).ok()?;
                    (pid > 1).then_some((key, id.as_str(), row, pid))
                })
        })
    })
}

#[derive(Clone, Debug)]
struct ProvenCarrier {
    team: String,
    seat: String,
    birth: String,
}

/// Only a stopped row's reuse claim can be superseded. These pins carry no
/// signal authority and never remove a PID from an expanded protection set.
#[derive(Clone, Debug, Default)]
pub(crate) struct CarrierExemptions(BTreeMap<u32, ProvenCarrier>);

impl CarrierExemptions {
    /// The caller supplies the original projection, even during replacement.
    /// Shutdown also requires the live edges to agree with its entry snapshot.
    pub(crate) fn capture(
        workspace: &Path, state: &Value, transport: &dyn Transport, panes: &[PaneInfo],
        seat: Option<&str>, table: Option<&[ProcessRow]>,
    ) -> Self {
        let team = crate::state::projection::team_state_key(state);
        let candidates: BTreeSet<_> = carriers(state, &team, true)
            .filter(|(_, _, row, pid)| row["status"] == "stopped"
                && observe(row, *pid).state == CarrierState::Reused)
            .map(|(_, _, _, pid)| pid).collect();
        let mut pins = Self::default();
        if candidates.is_empty() { return pins; }
        for (id, row) in state["agents"].as_object().into_iter().flatten() {
            if seat.is_some_and(|seat| seat != id)
                || row["status"].as_str().is_none_or(|s| s.is_empty() || s == "stopped")
                || row["agent_id"].as_str().is_some_and(|agent| agent != id)
            {
                continue;
            }
            let Some(pane) = panes.iter().find(|p| row["pane_id"] == p.pane_id.as_str()) else { continue };
            let Some(root) = pane.pane_pid else { continue };
            let Some(birth) = row["pane_birth_identity"].as_str().filter(|b| !b.is_empty()) else { continue };
            if pane_pid(row) != Some(root) || observe(row, root).state != CarrierState::Possible
                || !owned_pane(workspace, state, &team, row, transport, pane)
            {
                continue;
            }
            for &pid in &candidates {
                if let Some(birth) = verified_birth(pid, root, birth, table) {
                    pins.0.insert(pid, ProvenCarrier { team: team.clone(), seat: id.clone(), birth });
                }
            }
        }
        pins
    }

    pub(crate) fn exempts(&self, team: &str, id: &str, row: &Value, pid: u32, obs: &CarrierObservation) -> bool {
        let Some(pin) = self.0.get(&pid) else { return false };
        if row["status"] != "stopped" || obs.state != CarrierState::Reused
            || obs.birth.as_ref() != Some(&pin.birth) || (pin.team == team && pin.seat == id)
        {
            return false;
        }
        // The boot-time branch in observe precedes the recorded birth check.
        // A null, malformed or matching birth still vetoes the exception.
        pane_pid(row) != Some(pid) || row.get("pane_birth_identity").is_none_or(|recorded| {
            recorded.as_str().is_some_and(|old| old != pin.birth
                && old.split(':').all(|part| !part.is_empty()) && recorded_start_time(old).is_some())
        })
    }

    pub(crate) fn survivors(&self) -> impl Iterator<Item = u32> + '_ {
        self.0.iter().filter_map(|(&pid, pin)| (birth_identity(pid).as_ref() == Some(&pin.birth)).then_some(pid))
    }

    pub(crate) fn protected_roots(
        &self, state: &Value, include_siblings: bool, seat: Option<&str>,
    ) -> BTreeMap<u32, CarrierObservation> {
        let mut roots = BTreeMap::new();
        let selected = crate::state::projection::team_state_key(state);
        for (team, id, row, pid) in carriers(state, &selected, include_siblings) {
            let observation = observe(row, pid);
            let protect = match observation.state {
                CarrierState::Dead => false,
                CarrierState::Reused => !self.exempts(team, id, row, pid, &observation),
                CarrierState::Unknown => true,
                CarrierState::Possible => row["status"] == "stopped"
                    || seat.is_some_and(|target| team != selected || id != target)
                    || self.0.get(&pid).is_some_and(|pin| pin.team != team || pin.seat != id),
            };
            if protect && roots.get(&pid).is_none_or(|old: &CarrierObservation| old.state == CarrierState::Reused) {
                roots.insert(pid, observation);
            }
        }
        roots
    }
}

fn owned_pane(
    workspace: &Path, state: &Value, team: &str, row: &Value, transport: &dyn Transport, pane: &PaneInfo,
) -> bool {
    fn endpoint_of(value: &Value) -> Option<&str> {
        value["tmux_endpoint"].as_str().or_else(|| value["tmux_socket"].as_str())
    }
    let Some(endpoint) = transport.tmux_endpoint().filter(|s| !s.is_empty()) else { return false };
    let same_endpoint = |recorded: &str| crate::topology::same_endpoint(recorded, &endpoint);
    let same_workspace = |path: &Path| path == workspace || path.canonicalize()
        .is_ok_and(|p| workspace.canonicalize().is_ok_and(|w| p == w));
    if !endpoint_of(row).or_else(|| endpoint_of(state)).is_some_and(same_endpoint)
        || !endpoint_of(state).is_none_or(same_endpoint)
        || state["workspace"].as_str().is_some_and(|w| !same_workspace(Path::new(w)))
        || row["workspace"].as_str().is_some_and(|w| !same_workspace(Path::new(w)))
        || row["owner_team_id"].as_str().is_some_and(|key| key != team)
        || row["team_key"].as_str().is_some_and(|key| key != team)
        || row["session_name"].as_str().is_some_and(|s| s != pane.session.as_str())
        || state["session_name"] != pane.session.as_str()
        || pane.session.as_str().starts_with(crate::leader::LEADER_SESSION_PREFIX)
        || !pane.window_name.as_ref().is_some_and(|window| row["window"] == window.as_str())
        || !matches!(transport.liveness(&pane.pane_id), Ok(PaneLiveness::Live))
    {
        return false;
    }
    let Ok(Some(owner)) = transport.session_owner(&pane.session) else { return false };
    owner.team == team && !owner.generation.is_empty()
        && crate::state::projection::session_generation(state) == Some(owner.generation.as_str())
        && same_workspace(Path::new(&owner.workspace))
}

fn verified_birth(pid: u32, root: u32, root_birth: &str, table: Option<&[ProcessRow]>) -> Option<String> {
    use crate::platform::argv::parent_pid;
    let mut edges = Vec::new();
    let mut child = pid;
    while child != root {
        if child <= 1 || edges.iter().any(|(seen, _, _)| *seen == child) { return None; }
        let birth = birth_identity(child)?;
        let parent = parent_pid(child)?;
        if table.is_some_and(|rows| !rows.iter().any(|p| p.pid == child && p.ppid == parent)) { return None; }
        edges.push((child, birth, parent));
        child = parent;
    }
    if table.is_some_and(|rows| !rows.iter().any(|p| p.pid == root))
        || birth_identity(root).as_deref() != Some(root_birth)
        || edges.iter().any(|(child, birth, parent)| {
            parent_pid(*child) != Some(*parent) || birth_identity(*child).as_ref() != Some(birth)
        })
    {
        return None;
    }
    Some(edges.into_iter().next().map_or_else(|| root_birth.to_owned(), |(_, birth, _)| birth))
}

pub(crate) fn protected_roots(state: &Value, include_siblings: bool) -> BTreeMap<u32, CarrierObservation> {
    CarrierExemptions::default().protected_roots(state, include_siblings, None)
}

/// Closing a containing pane also threatens a protected child. Conversely, a
/// descendant cannot regain kill eligibility through another discovery path.
pub(crate) fn protected_target(
    pid: u32,
    roots: &std::collections::BTreeMap<u32, CarrierObservation>,
) -> Option<&str> {
    fn ancestor(ancestor: u32, mut child: u32) -> bool {
        let mut seen = std::collections::BTreeSet::new();
        while child > 1 && seen.insert(child) {
            if child == ancestor {
                return true;
            }
            let parent = crate::platform::argv::parent_pid(child);
            // On Darwin a root daemon's birth record can be private while its
            // parent is publicly observable. Only a proven chain is disjoint.
            #[cfg(target_os = "macos")]
            let parent = parent.or_else(|| crate::platform::argv::parent_pid_unix(child));
            // An observed PPID 0 ends the visible tree (e.g. Linux kthreadd).
            // Only a missing observation leaves this live process's ancestry unknown.
            let Some(parent) = parent else {
                return !matches!(
                    crate::platform::process::pid_liveness(child),
                    Ok(crate::platform::process::ProcessLiveness::Dead)
                );
            };
            child = parent;
        }
        child > 1 // A changing/cyclic ancestry is not proof of separation.
    }
    roots.iter().find_map(|(root, observation)| {
        (ancestor(*root, pid) || ancestor(pid, *root)).then_some(observation.detail.as_str())
    })
}

/// Reject PID reuse when a live receiver presents a handshake written by an
/// earlier process. Unknown OS evidence cannot establish a native capability.
pub(crate) fn process_started_at(pid: u32) -> Option<DateTime<Utc>> {
    recorded_start_time(&birth_identity(pid)?)
}

pub(crate) fn recorded_start_time(birth: &str) -> Option<DateTime<Utc>> {
    birth_time(birth, boot_time())
}

fn birth_time(birth: &str, boot: Option<DateTime<Utc>>) -> Option<DateTime<Utc>> {
    let parts: Vec<_> = birth.split(':').collect();
    match parts.as_slice() {
        ["macos", seconds, micros] => {
            let micros: u32 = micros.parse().ok()?;
            if micros >= 1_000_000 {
                return None;
            }
            DateTime::from_timestamp(seconds.parse().ok()?, micros * 1000)
        }
        #[cfg(target_os = "linux")]
        ["linux", _, ticks] => {
            let ticks: u64 = ticks.parse().ok()?;
            // SAFETY: sysconf only reads the kernel clock-tick frequency.
            let hz = u64::try_from(unsafe { libc::sysconf(libc::_SC_CLK_TCK) })
                .ok()
                .filter(|hz| *hz > 0)?;
            let elapsed =
                std::time::Duration::new(ticks / hz, ((ticks % hz) * 1_000_000_000 / hz) as u32);
            boot?.checked_add_signed(Duration::from_std(elapsed).ok()?)
        }
        _ => {
            let _ = boot;
            None
        }
    }
}

fn boot_time() -> Option<DateTime<Utc>> {
    #[cfg(target_os = "macos")]
    {
        let mut boot = libc::timeval {
            tv_sec: 0,
            tv_usec: 0,
        };
        let mut size = std::mem::size_of_val(&boot);
        // SAFETY: the output pointer and length describe a writable timeval;
        // this read-only sysctl supplies no new value and cannot signal a PID.
        let result = unsafe {
            libc::sysctlbyname(
                c"kern.boottime".as_ptr(),
                (&mut boot as *mut libc::timeval).cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if result != 0 || size != std::mem::size_of_val(&boot) {
            return None;
        }
        let micros = u32::try_from(boot.tv_usec)
            .ok()
            .filter(|value| *value < 1_000_000)?;
        DateTime::from_timestamp(boot.tv_sec, micros * 1000)
    }
    #[cfg(target_os = "linux")]
    {
        let stat = std::fs::read_to_string("/proc/stat").ok()?;
        let seconds = stat
            .lines()
            .find_map(|line| line.strip_prefix("btime "))?
            .trim()
            .parse()
            .ok()?;
        DateTime::from_timestamp(seconds, 0)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        None
    }
}
