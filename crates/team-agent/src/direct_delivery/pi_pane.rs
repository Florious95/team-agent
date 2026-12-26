//! The tmux carrier can be a persistent shell. Neither its PID nor its
//! current-command label establishes who is reading the terminal.
mod session;

use self::session::{launch_session, shell_session};
use super::{native_output, tmux, Directory, Endpoint};
use crate::lifecycle::carrier;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

pub(crate) const EMPTY: &str = "pi_pane: no Pi on the pane tty";
const UNKNOWN: &str = "pi_pane: cannot verify a single foreground Pi on the pane tty";
const CHANGED: &str = "pi_pane: occupant changed or is still starting";
pub(crate) const CLAIM: &str = "pi_pane: identity or session mismatch; explicit claim required";

pub(super) fn identity_changed(error: &str) -> bool {
    error == CLAIM || error == CHANGED
}

pub(crate) fn is_pi(row: &Value) -> bool {
    matches!(row["provider"].as_str(), Some("pi" | "pi_tui"))
        && !crate::contract_runtime::framework::is_contract(row)
}

pub(crate) use session::replay_identity;
pub(super) use session::Paste;

#[derive(PartialEq)]
pub(crate) struct PiPane {
    pub(super) root: u32,
    pub(super) server: u32,
    pub(super) paste: Paste,
    pub(super) alternate: bool,
    pub(crate) rpc: bool,
    supervised: bool,
    root_birth: String,
    nonce: String,
    occupant: Value,
}

fn output(cmd: &Command, deadline: Instant) -> Result<String, String> {
    let out = native_output(cmd, deadline)?;
    out.success.then_some(out.stdout).ok_or(UNKNOWN.into())
}

fn foreground(tty: &str, root: u32, deadline: Instant) -> Result<u32, String> {
    let term = tty.strip_prefix("/dev/").ok_or(UNKNOWN)?;
    let list = output(
        Command::new("ps").args([
            "-ww",
            "-t",
            term,
            "-o",
            "pid=,ppid=,pgid=,tpgid=,stat=,comm=",
        ]),
        deadline,
    )?;
    let mut parents = std::collections::HashMap::new();
    let mut pi = None;
    for line in list.lines() {
        let mut parts = line.split_whitespace();
        let mut number = || parts.next()?.parse::<u32>().ok();
        let (pid, parent, group, fg) = (
            number().ok_or(UNKNOWN)?,
            number().ok_or(UNKNOWN)?,
            number(),
            number(),
        );
        let status = parts.next().ok_or(UNKNOWN)?;
        parents.insert(pid, parent);
        if parts.next() == Some("pi") {
            // Linux comm names a shell script after the script, not its
            // interpreter. A non-exec wrapper is not a second Pi.
            let image = team_agent_contract::host::process::process_executable_path(pid)
                .map_err(|_| UNKNOWN)?;
            match image.file_name().and_then(|s| s.to_str()) {
                Some("node" | "pi" | "bun") => {}
                #[cfg(target_os = "linux")]
                Some("bash" | "sh" | "dash" | "zsh" | "fish" | "ksh") => continue,
                _ => return Err(UNKNOWN.into()),
            }
            if pi.is_some() || group.is_none() || group != fg || status.starts_with(['T', 'Z']) {
                return Err(UNKNOWN.into());
            }
            pi = Some(pid);
        }
    }
    let pid = pi.ok_or(EMPTY)?;
    let mut p = pid;
    while p != root {
        p = parents.remove(&p).ok_or(UNKNOWN)?;
    }
    Ok(pid)
}

#[cfg(target_os = "linux")]
fn tty_cwd(pid: u32, tty: &str, _deadline: Instant) -> Result<PathBuf, String> {
    let proc = PathBuf::from(format!("/proc/{pid}"));
    if std::fs::read_link(proc.join("fd/0")).ok().as_deref() != Some(Path::new(tty)) {
        return Err(UNKNOWN.into());
    }
    proc.join("cwd").canonicalize().map_err(|_| UNKNOWN.into())
}

#[cfg(not(target_os = "linux"))]
fn tty_cwd(pid: u32, tty: &str, deadline: Instant) -> Result<PathBuf, String> {
    let files = output(
        Command::new("lsof").args(["-nP", "-a", "-p", &pid.to_string(), "-d", "cwd,0", "-Fn"]),
        deadline,
    )?;
    let mut cwd = None;
    let mut stdin = None;
    let mut fd = "";
    for line in files.lines() {
        if let Some(f) = line.strip_prefix('f') {
            fd = f;
        } else if let Some(path) = line.strip_prefix('n') {
            match fd {
                "cwd" => cwd = Some(path),
                "0" => stdin = Some(path),
                _ => {}
            }
        }
    }
    if stdin != Some(tty) {
        return Err(UNKNOWN.into());
    }
    Path::new(cwd.ok_or(UNKNOWN)?)
        .canonicalize()
        .map_err(|_| UNKNOWN.into())
}

// Read only. After a hard TUI exit tmux can retain both screen flags even
// though the replacement RPC process has a canonical input line.
fn canonical(tty: &str, deadline: Instant) -> Result<bool, String> {
    let device = if cfg!(target_os = "linux") {
        "-F"
    } else {
        "-f"
    };
    let settings = output(Command::new("stty").args([device, tty, "-a"]), deadline)?;
    match settings
        .split_ascii_whitespace()
        .map(|s| s.trim_end_matches(';'))
        .find(|s| matches!(*s, "icanon" | "-icanon"))
    {
        Some("icanon") => Ok(true),
        Some(_) => Ok(false),
        None => Err(UNKNOWN.into()),
    }
}

pub(crate) fn observe(e: &Endpoint, deadline: Instant) -> Result<PiPane, String> {
    observe_bound(e, deadline, &Value::Null)
}

fn observe_bound(e: &Endpoint, deadline: Instant, prior: &Value) -> Result<PiPane, String> {
    if !e
        .pane_id
        .strip_prefix('%')
        .is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
    {
        return Err(UNKNOWN.into());
    }
    let pane = output(tmux(&e.socket).args(["display-message", "-p", "-t", &e.pane_id,
        &format!("#{{pane_dead}}|#{{pane_pid}}|#{{pid}}|#{{pane_tty}}|#{{bracket_paste_flag}}|#{{alternate_on}}|#{{pane_in_mode}}|#{{version}}|#{{pane_current_command}}|#{{@team_agent_pane_binding_nonce}}|#{{{}}}|#{{pane_start_command}}", crate::tmux_backend::PROVIDER_EXIT_STATUS_OPTION)]), deadline)?;
    let fields = pane.trim_end().splitn(12, '|').collect::<Vec<_>>();
    let ["0", root, server, tty, bracket @ ("0" | "1" | ""), alternate @ ("0" | "1"), mode @ ("0" | "1"), version, current, nonce, status, command] =
        fields.as_slice()
    else {
        return Err(UNKNOWN.into());
    };
    let root = root.parse().map_err(|_| UNKNOWN)?;
    let server = server.parse().map_err(|_| UNKNOWN)?;
    let pid = foreground(tty, root, deadline)?;
    let birth = carrier::birth_identity(pid).ok_or(UNKNOWN)?;
    let cwd = tty_cwd(pid, tty, deadline)?;
    let supervisor = (*status == "running")
        .then(|| session::supervised(pid, root, &e.agent, &cwd))
        .flatten();
    let (session, supervisor) = match supervisor {
        Some((session, rpc)) => (session, Some(rpc)),
        None if pid == root => (launch_session(command, &cwd), None),
        None => (None, None),
    };
    // Copy mode shows the overlay's paste flag (zero). Only a real raw
    // editor can take the TUI path; the actuator rechecks after cancellation.
    let overlay = *mode == "1";
    let legacy = bracket.is_empty();
    let bracket = *bracket == "1" || overlay;
    let alternate = *alternate == "1";
    let rpc = !legacy && !bracket || canonical(tty, deadline)?;
    if !legacy && bracket && (!alternate || overlay) && rpc {
        return Err(UNKNOWN.into());
    }
    let occupant = json!({"pid":pid,"birth":birth,"cwd":cwd,"session":session,
        "server":server,"server_birth":carrier::birth_identity(server).ok_or(UNKNOWN)?,
        "pane":e.pane_id,"socket":e.socket});
    let mut sample = PiPane {
        root,
        server,
        paste: Paste::Flag(bracket),
        alternate,
        rpc,
        supervised: supervisor.is_some(),
        nonce: nonce.to_string(),
        root_birth: carrier::birth_identity(root).ok_or(UNKNOWN)?,
        occupant,
    };
    // A same-generation replacement may still have the last editor receipt.
    // During startup, do not treat a verified TUI launch as an RPC surface.
    if !legacy && e.agent != "leader" && supervisor == Some(false) && rpc {
        sample.paste = Paste::Unknown;
    }
    if legacy {
        // Identity is usable by an early MCP child before the editor is
        // drawn. Only settled() authorizes input on a proven surface.
        session::classify_legacy(
            &mut sample,
            version,
            current,
            command,
            supervisor,
            overlay,
            prior,
        );
        if sample.rpc && editor_visible(e, deadline)? && !session::shell_rpc(&sample) {
            return Err(UNKNOWN.into());
        }
    }
    Ok(sample)
}

fn editor_visible(e: &Endpoint, deadline: Instant) -> Result<bool, String> {
    let screen = super::capture_screen(&e.socket, &e.pane_id, deadline)?;
    Ok(team_agent_contract::providers::pi::interaction::composer_status(&screen.stdout).is_some())
}

// Explicit claims and first starts already verified a terminal caller.
// Capture Pi separately when it is an ancestor (not merely a pane label).
pub(crate) fn stamp_caller(row: &mut Value) -> Result<bool, String> {
    if !is_pi(row) || crate::structured::managed(row) {
        return Ok(false);
    }
    let e = Endpoint {
        agent: "leader".into(),
        socket: row["tmux_socket"].as_str().ok_or(CLAIM)?.into(),
        pane_id: row["pane_id"].as_str().ok_or(CLAIM)?.into(),
        dialect: "pi".into(),
    };
    let pi = observe(&e, Instant::now() + Duration::from_secs(2))?;
    if carrier::pane_pid(row) != Some(pi.root) {
        return Err(CLAIM.into());
    }
    let occupant = pi.caller_after(&crate::state::caller::ancestors(), &row["pi_occupant"])?;
    pi.stamp(row, occupant);
    Ok(true)
}

impl PiPane {
    pub(crate) fn verify(&self, e: &Endpoint, deadline: Instant) -> Result<(), String> {
        if &observe_bound(e, deadline, &self.occupant)? != self {
            return Err(CHANGED.into());
        }
        Ok(())
    }

    pub(super) fn verify_bound(
        &self,
        d: &Directory,
        e: &Endpoint,
        deadline: Instant,
    ) -> Result<(), String> {
        let current = super::directory(&d.workspace, d.team.as_deref())?;
        let row = current.recipient(&e.agent)?;
        let expected = d.recipient(&e.agent)?;
        if current.requires_structured(&e.agent)
            || current.endpoint(&e.agent)?.socket != e.socket
            || [
                "provider",
                "pane_id",
                "status",
                "owner_epoch",
                "leader_session_uuid",
                "pi_occupant",
                "pi_editor_generation",
                "session_id",
                "_pending_session_id",
                "spawn_epoch",
                "binding_nonce",
            ]
            .iter()
            .any(|&k| row[k] != expected[k])
            || row["pi_occupant"]["pid"] != self.occupant["pid"]
            || row["pi_occupant"]["birth"] != self.occupant["birth"]
        {
            return Err(CLAIM.into());
        }
        self.verify(e, deadline)
    }

    pub(super) fn settled(e: &Endpoint, deadline: Instant, prior: &Value) -> Result<Self, String> {
        let sample = observe_bound(e, deadline, prior)?;
        // A starting editor briefly looks exactly like RPC. Linux btime is
        // rounded down to whole seconds, so discount that possible overestimate.
        let age = sample.occupant["birth"]
            .as_str()
            .and_then(carrier::recorded_start_time)
            .and_then(|birth| (chrono::Utc::now() - birth).to_std().ok())
            .unwrap_or_default()
            .saturating_sub(Duration::from_secs(u64::from(cfg!(target_os = "linux"))));
        let remaining = Duration::from_secs(1).saturating_sub(age);
        if !remaining.is_zero() {
            std::thread::sleep(remaining.min(deadline.saturating_duration_since(Instant::now())));
        }
        sample.verify(e, deadline)?;
        if sample.paste == Paste::Unknown {
            return Err(UNKNOWN.into());
        }
        if !sample.rpc
            && (sample.paste == Paste::LegacyEditor
                || sample.alternate
                || sample.occupant["pid"] != sample.root)
            && !editor_visible(e, deadline)?
        {
            return Err("non_composer: Pi editor not visible; input withheld".into());
        }
        Ok(sample)
    }

    fn identified(&self, prior: &Value) -> Value {
        let mut current = self.occupant.clone();
        if !self.supervised && current["session"].is_null() {
            current["session"] = json!(shell_session(self, &mut current, prior));
        }
        current
    }

    pub(crate) fn caller(&self, chain: &[u32]) -> Result<Value, String> {
        self.caller_after(chain, &Value::Null)
    }

    fn caller_after(&self, chain: &[u32], prior: &Value) -> Result<Value, String> {
        if !chain.iter().skip(1).any(|&p| self.occupant["pid"] == p) {
            return Err(CLAIM.into());
        }
        session::caller_id(self, prior, self.identified(prior))
    }

    pub(crate) fn stamp(&self, row: &mut Value, occupant: Value) {
        row["pane_pid"] = json!(self.root);
        row["pane_birth_identity"] = json!(self.root_birth);
        row["pi_occupant"] = occupant;
    }

    pub(crate) fn bind(
        &self,
        d: &Directory,
        e: &Endpoint,
        caller: Option<&[u32]>,
    ) -> Result<bool, String> {
        let row = d.recipient(&e.agent)?;
        let leader = e.agent == "leader";
        if d.requires_structured(&e.agent)
            || !is_pi(row)
            || leader && crate::structured::managed(&d.state["team_owner"])
            || leader
                && row["status"] != "attached"
                && !(d.state.get("leader_receiver").is_none() && row["status"].is_null())
            || !leader && row["status"] != "running"
            || row["binding_nonce"]
                .as_str()
                .is_some_and(|n| !n.is_empty() && n != self.nonce)
        {
            return Err(CLAIM.into());
        }
        let old = &row["pi_occupant"];
        let mut next = match caller {
            Some(chain) => self.caller_after(chain, old)?,
            None if old["session"].is_string()
                && old["pid"] == self.occupant["pid"]
                && old["birth"] == self.occupant["birth"] =>
            {
                self.occupant.clone()
            }
            None => self.identified(old),
        };
        let prev = carrier::pane_pid(row).ok_or(CLAIM)?;
        let carrier_changed = self.root != prev
            || row
                .get("pane_birth_identity")
                .is_some_and(|b| b != &self.root_birth);
        if old.is_object()
            && (["server", "server_birth", "pane", "cwd"]
                .iter()
                .any(|&k| old[k] != next[k])
                || !old["socket"]
                    .as_str()
                    .is_some_and(|s| crate::topology::same_endpoint(s, &e.socket)))
        {
            return Err(CLAIM.into());
        }
        let cwd = row["spawn_cwd"]
            .as_str()
            .map(Path::new)
            .unwrap_or(&d.workspace);
        if !(old.is_object() && leader && row["scope_authority"] == "explicit_claim")
            && next["cwd"] != json!(cwd.canonicalize().map_err(|_| CLAIM)?)
        {
            return Err(CLAIM.into());
        }
        let replacement = carrier_changed
            || old.is_object() && (old["pid"] != next["pid"] || old["birth"] != next["birth"]);
        let mut sessions = [
            &old["session"],
            &row["session_id"],
            &row["_pending_session_id"],
            &row["native_session"]["expected_session_id"],
        ]
        .into_iter()
        .filter_map(Value::as_str)
        .filter(|s| !s.is_empty());
        let session = sessions.next();
        // Plain team-agent pi lets Pi allocate its own UUID. Its original,
        // single-use supervisor is the launch proof, never a renewal proof.
        let first_launch = leader
            && !old.is_object()
            && !carrier_changed
            && row["pane_birth_identity"] == self.root_birth
            && row["native_session"]["pane_id"] == e.pane_id
            && row["native_session"]["leader_session_uuid"] == row["leader_session_uuid"]
            && session.is_none()
            && (self.supervised || session::exec_supervised(&next, &row["native_session"]));
        if (replacement || !old.is_object() && !first_launch)
            && !session::proves_launch(self, old, &next, session)
        {
            return Err(CLAIM.into());
        }
        if sessions.any(|id| Some(id) != session)
            || session
                .zip(next["session"].as_str())
                .is_some_and(|(a, b)| a != b)
        {
            return Err(CLAIM.into());
        }
        if replacement {
            let previous = if old.is_object() {
                u32::try_from(old["pid"].as_u64().ok_or(CLAIM)?).map_err(|_| CLAIM)?
            } else {
                prev
            };
            let birth = if old.is_object() {
                &old["birth"]
            } else {
                &row["pane_birth_identity"]
            };
            let gone = crate::platform::process::pid_has_exited(previous)
                || carrier::birth_identity(previous)
                    .as_deref()
                    .zip(birth.as_str())
                    .is_some_and(|(a, b)| a != b);
            if !gone || carrier_changed && !carrier::observe(row, prev).state.gone() {
                return Err(CLAIM.into());
            }
        }
        session::inherit_launch(old, &mut next);
        if next["session"].is_null() {
            next["session"] = json!(session);
        }
        if old == &next && !carrier_changed {
            return Ok(false);
        }
        self.commit(d, e, next)?;
        Ok(true)
    }

    pub(super) fn commit(&self, d: &Directory, e: &Endpoint, next: Value) -> Result<(), String> {
        let team = d.team.as_deref().ok_or(CLAIM)?;
        let row = d.recipient(&e.agent)?;
        let mut updated = row.clone();
        self.stamp(&mut updated, next);
        crate::state::repository::StateRepository::new(&d.workspace)
            .commit_pi_occupant(team, &e.agent, row, &updated)
            .map_err(|err| err.to_string())?;
        if e.agent == "leader" {
            crate::leader::registry::register_binding_from_state_best_effort(
                &d.workspace,
                Some(team),
                "pi-pane",
            );
        }
        Ok(())
    }
}
