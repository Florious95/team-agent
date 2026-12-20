use super::{row, Result, FAILED, INVALID};
use crate::direct_delivery::{directory, Directory};
use crate::lifecycle::carrier;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::{
    fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt},
    net::UnixStream,
};
use std::path::{Path, PathBuf};
use std::time::Instant;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Marker {
    pub v: u8,
    pub generation: String,
    pub socket: PathBuf,
}

pub(crate) fn nonce() -> Result<String> {
    let mut bytes = [0u8; 16];
    File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .map_err(|_| FAILED)?;
    Ok(format!("{:032x}", u128::from_ne_bytes(bytes)))
}

impl Marker {
    pub(super) fn dir(&self) -> Result<&Path> {
        if self.v != 1
            || self.generation.len() != 32
            || !self.generation.bytes().all(|b| b.is_ascii_hexdigit())
            || self.socket != socket_path(&self.generation)?
        {
            return Err(INVALID.into());
        }
        let dir = self.socket.parent().ok_or(INVALID)?;
        let m = metadata(dir, 0o700)?;
        if !m.is_dir() {
            return Err(INVALID.into());
        }
        Ok(dir)
    }
    pub(super) fn stamp(&self) -> Result<Stamp> {
        self.dir()?;
        let m = metadata(&self.socket, 0o600)?;
        if !m.file_type().is_socket() || m.nlink() != 1 {
            return Err(INVALID.into());
        }
        Ok(stamp(&m))
    }
}

fn socket_path(generation: &str) -> Result<PathBuf> {
    let root = ["TEAM_AGENT_TEST_TMP", "TMPDIR"]
        .into_iter()
        .filter_map(std::env::var_os)
        .find(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    if !root.is_absolute() {
        return Err(INVALID.into());
    }
    let tmp = root.canonicalize().map_err(|_| INVALID)?;
    // Leave one byte for NUL and five for the two separators and "rpc".
    // Shorten the private directory, never escape an isolated temp root.
    let budget = 98usize.saturating_sub(tmp.as_os_str().len());
    let name = if budget >= 6 + generation.len() {
        format!("ta-pi-{generation}")
    } else if budget >= 16 {
        // Exclusive creation prevents a prefix collision from sharing a socket.
        // The full generation is still checked in scope, state and every frame.
        generation[..budget.min(generation.len())].to_owned()
    } else {
        return Err("pi_rpc: temporary root too long for Unix socket".into());
    };
    Ok(tmp.join(name).join("rpc"))
}

pub(super) type Stamp = (u64, u64);
fn stamp(m: &fs::Metadata) -> Stamp {
    (m.dev(), m.ino())
}
fn metadata(path: &Path, mode: u32) -> Result<fs::Metadata> {
    let m = fs::symlink_metadata(path).map_err(|_| INVALID)?;
    if m.uid() != unsafe { libc::geteuid() } || m.mode() & 0o7777 != mode {
        return Err(INVALID.into());
    }
    Ok(m)
}

pub(super) fn create(path: &Path, value: &impl Serialize) -> Result<Stamp> {
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|_| FAILED)?;
    let bytes = serde_json::to_vec(value).map_err(|_| FAILED)?;
    f.write_all(&bytes)
        .and_then(|()| f.sync_all())
        .map_err(|_| FAILED)?;
    Ok(stamp(&f.metadata().map_err(|_| FAILED)?))
}

pub(super) fn load<T: serde::de::DeserializeOwned>(path: &Path) -> Result<(T, Stamp)> {
    let m = metadata(path, 0o600)?;
    if !m.is_file() || m.nlink() != 1 || m.len() > 64 * 1024 {
        return Err(INVALID.into());
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|_| INVALID)?;
    if stamp(&file.metadata().map_err(|_| INVALID)?) != stamp(&m) {
        return Err(INVALID.into());
    }
    let v = serde_json::from_reader(file.take(64 * 1024)).map_err(|_| INVALID)?;
    Ok((v, stamp(&m)))
}

pub(super) fn remove(path: &Path, expected: Stamp) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| stamp(&m) == expected) && fs::remove_file(path).is_ok()
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Scope {
    pub workspace: PathBuf,
    pub team: String,
    pub agent: String,
    pub marker: Marker,
}

pub struct Prepared {
    pub marker: Marker,
    pub(super) dir_stamp: Stamp,
    pub(super) scope_stamp: Stamp,
    keep: bool,
}

pub fn prepare(workspace: &Path, team: &str, agent: &str) -> Result<Prepared> {
    let generation = nonce()?;
    let marker = Marker {
        v: 1,
        socket: socket_path(&generation)?,
        generation,
    };
    let workspace = crate::model::paths::canonical_run_workspace(workspace).map_err(|_| INVALID)?;
    if !workspace.is_absolute() || team.is_empty() || agent.is_empty() {
        return Err(INVALID.into());
    }
    let scope = Scope {
        workspace,
        team: team.into(),
        agent: agent.into(),
        marker: marker.clone(),
    };
    let dir = marker.socket.parent().ok_or(INVALID)?;
    fs::DirBuilder::new()
        .mode(0o700)
        .create(dir)
        .map_err(|_| FAILED)?;
    let dir_stamp = stamp(&metadata(dir, 0o700)?);
    let scope_stamp = create(&dir.join("scope"), &scope)?;
    Ok(Prepared {
        marker,
        dir_stamp,
        scope_stamp,
        keep: false,
    })
}

impl Prepared {
    pub fn wrap(&self, argv: &mut Vec<String>) -> Result<()> {
        if argv.first().is_none_or(|s| s != "pi") {
            return Err("pi_rpc requires bare pi".into());
        }
        let exe = std::env::current_exe().map_err(|_| INVALID)?;
        if !exe.is_absolute() {
            return Err(INVALID.into());
        }
        argv.splice(
            ..0,
            [
                exe.to_str().ok_or(INVALID)?.to_string(),
                "__pi-rpc-relay".into(),
                self.marker.socket.to_str().ok_or(INVALID)?.into(),
                self.marker.generation.clone(),
                "--".into(),
            ],
        );
        Ok(())
    }
    /// Transfer cleanup to the released relay (otherwise Drop rolls back).
    pub fn keep(mut self) {
        self.keep = true;
    }

    pub(super) fn recover(marker: Marker) -> Result<(Self, Scope)> {
        let dir = marker.dir()?;
        let dir_stamp = stamp(&metadata(dir, 0o700)?);
        let (scope, scope_stamp) = load::<Scope>(&dir.join("scope"))?;
        if scope.marker != marker {
            return Err(INVALID.into());
        }
        Ok((
            Self {
                marker,
                dir_stamp,
                scope_stamp,
                keep: false,
            },
            scope,
        ))
    }
}
impl Drop for Prepared {
    fn drop(&mut self) {
        if self.keep {
            return;
        }
        if let Ok(dir) = self.marker.dir() {
            if metadata(dir, 0o700).is_ok_and(|m| stamp(&m) == self.dir_stamp)
                && fs::symlink_metadata(&self.marker.socket)
                    .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
            {
                remove(&dir.join("scope"), self.scope_stamp);
                let _ = fs::remove_dir(dir);
            }
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Target {
    pub scope: Scope,
    binding: Value,
    pane: String,
    tmux: String,
    pid: u32,
    birth: String,
}

fn field<'a>(row: &'a Value, key: &str) -> Result<&'a str> {
    row[key]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| INVALID.into())
}

impl Target {
    pub fn resolve(d: &Directory, agent: &str) -> Result<Self> {
        let r = row(&d.state, agent);
        if agent == "leader" && r["status"] != "attached" {
            return Err(INVALID.into());
        }
        let endpoint = d.endpoint(agent)?;
        Self::from_record(d, agent, r, endpoint.pane_id, endpoint.socket)
    }

    // A stopped team has no delivery receiver. Only the frontend can remain
    // attached to the original launch, never to a stale or malformed receiver.
    fn retained(d: &Directory, agent: &str) -> bool {
        agent == "leader" && d.state["status"] == "shutdown" && d.state["leader_receiver"].is_null()
    }

    pub fn for_attach(d: &Directory, agent: &str) -> Result<Self> {
        if !Self::retained(d, agent) {
            return Self::resolve(d, agent);
        }
        let owner = &d.state["team_owner"];
        let pane = field(owner, "pane_id")?;
        let socket = field(owner, "tmux_socket")?;
        let launch = &d.state["leader_client"];
        if !launch.is_null()
            && (launch["leader_session_uuid"] != owner["leader_session_uuid"]
                || launch["pane_id"] != pane
                || carrier::pane_pid(launch) != carrier::pane_pid(owner)
                || launch["pane_birth_identity"] != owner["pane_birth_identity"]
                || !crate::topology::same_endpoint(field(launch, "tmux_socket")?, socket))
        {
            return Err(INVALID.into());
        }
        Self::from_record(d, agent, owner, pane.into(), socket.into())
    }

    fn from_record(
        d: &Directory,
        agent: &str,
        r: &Value,
        pane: String,
        tmux: String,
    ) -> Result<Self> {
        if r["provider"] != "pi" {
            return Err(INVALID.into());
        }
        let marker: Marker = serde_json::from_value(r["pi_rpc"].clone()).map_err(|_| INVALID)?;
        marker.dir()?;
        let binding = if agent == "leader" {
            let uuid = field(r, "leader_session_uuid")?;
            let epoch = r["owner_epoch"]
                .as_u64()
                .filter(|e| *e > 0)
                .ok_or(INVALID)?;
            let owner = &d.state["team_owner"];
            if (!owner["leader_session_uuid"].is_null() && owner["leader_session_uuid"] != uuid)
                || (!owner["owner_epoch"].is_null() && owner["owner_epoch"] != epoch)
                || (!d.state["owner_epoch"].is_null() && d.state["owner_epoch"] != epoch)
            {
                return Err(INVALID.into());
            }
            json!({"leader_session_uuid":uuid,"owner_epoch":epoch,"nonce":r["nonce"]})
        } else {
            if !crate::pi_args::validate(&crate::pi_args::from_row(r)?)?
                || !r["pi_editor_generation"].is_null()
            {
                return Err(INVALID.into());
            }
            json!({"station_instance_id":field(r,"station_instance_id")?})
        };
        let scope = Scope {
            workspace: d.workspace.clone(),
            team: d.team.clone().ok_or(INVALID)?,
            agent: agent.into(),
            marker,
        };
        Ok(Self {
            scope,
            binding,
            pane,
            tmux,
            pid: carrier::pane_pid(r).ok_or(INVALID)?,
            birth: field(r, "pane_birth_identity")?.into(),
        })
    }

    pub fn verify_attach(&self, proof: &Proof, deadline: Instant) -> Result<()> {
        let s = &self.scope;
        if Proof::read(&s.marker)? != *proof {
            return Err(INVALID.into());
        }
        let d = directory(&s.workspace, Some(&s.team)).map_err(|_| INVALID)?;
        // Includes the original marker, logical session, epoch, pane and carrier.
        if Self::for_attach(&d, &s.agent)? != *self {
            return Err(INVALID.into());
        }
        if Self::retained(&d, &s.agent) {
            d.verify_retained_pi_frontend(&self.tmux, &self.pane, self.pid, deadline)
                .map_err(|_| INVALID)?;
        } else {
            d.verify_pi_rpc(&s.agent, self.pid, deadline)
                .map_err(|_| INVALID)?;
        }
        self.carrier(proof.relay)
    }

    pub fn current(&self) -> Result<Directory> {
        let s = &self.scope;
        let d = directory(&s.workspace, Some(&s.team)).map_err(|_| INVALID)?;
        if Self::resolve(&d, &s.agent)? != *self {
            return Err(INVALID.into());
        }
        Ok(d)
    }
    pub fn verify(&self, relay: u32, deadline: Instant) -> Result<Directory> {
        let d = self.current()?;
        d.verify_pi_rpc(&self.scope.agent, self.pid, deadline)
            .map_err(|_| INVALID)?;
        self.carrier(relay)?;
        Ok(d)
    }
    pub fn carrier(&self, relay: u32) -> Result<()> {
        if carrier::birth_identity(self.pid).as_deref() != Some(&self.birth)
            || !descendant(relay, self.pid)
        {
            return Err(INVALID.into());
        }
        Ok(())
    }
    pub fn provenance(&self) -> Value {
        json!({"v":1,"generation":self.scope.marker.generation,"binding":self.binding})
    }
}

fn descendant(mut pid: u32, ancestor: u32) -> bool {
    for _ in 0..64 {
        if pid == ancestor {
            return true;
        }
        if pid <= 1 {
            return false;
        }
        pid = crate::platform::argv::parent_pid(pid).unwrap_or(0);
    }
    false
}

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, Eq)]
pub(super) struct Proof {
    pub relay: u32,
    pub pi: u32,
    relay_birth: String,
    pi_birth: String,
    socket: Stamp,
    dir: Stamp,
}
impl Proof {
    pub fn new(marker: &Marker, pi: u32) -> Result<Self> {
        let relay = std::process::id();
        Ok(Self {
            relay,
            pi,
            relay_birth: carrier::birth_identity(relay).ok_or(INVALID)?,
            pi_birth: carrier::birth_identity(pi).ok_or(INVALID)?,
            socket: marker.stamp()?,
            dir: stamp(&metadata(marker.dir()?, 0o700)?),
        })
    }
    pub fn read(marker: &Marker) -> Result<Self> {
        let (proof, _) = load::<Self>(&marker.dir()?.join("proof"))?;
        proof.verify(marker)?;
        Ok(proof)
    }
    pub fn verify(&self, marker: &Marker) -> Result<()> {
        if stamp(&metadata(marker.dir()?, 0o700)?) != self.dir
            || self.socket != marker.stamp()?
            || carrier::birth_identity(self.relay).as_deref() != Some(&self.relay_birth)
            || carrier::birth_identity(self.pi).as_deref() != Some(&self.pi_birth)
            || crate::platform::argv::parent_pid(self.pi) != Some(self.relay)
        {
            return Err(INVALID.into());
        }
        Ok(())
    }
}

pub(super) fn peer(stream: &UnixStream) -> Result<u32> {
    let fd = stream.as_raw_fd();
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let (pid, uid) = unsafe {
        let mut cred: libc::ucred = std::mem::zeroed();
        let mut size = std::mem::size_of_val(&cred) as libc::socklen_t;
        if libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut size,
        ) != 0
        {
            return Err(INVALID.into());
        }
        (cred.pid, cred.uid)
    };
    #[cfg(target_os = "macos")]
    let (pid, uid) = unsafe {
        let (mut uid, mut gid, mut pid) = (0, 0, 0i32);
        let mut size = std::mem::size_of_val(&pid) as libc::socklen_t;
        if libc::getpeereid(fd, &mut uid, &mut gid) != 0
            || libc::getsockopt(
                fd,
                libc::SOL_LOCAL,
                libc::LOCAL_PEERPID,
                (&mut pid as *mut i32).cast(),
                &mut size,
            ) != 0
        {
            return Err(INVALID.into());
        }
        (pid, uid)
    };
    #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
    let (pid, uid) = (0i32, 0u32);
    if uid != unsafe { libc::geteuid() } || pid <= 1 {
        return Err(INVALID.into());
    }
    Ok(pid as u32)
}
