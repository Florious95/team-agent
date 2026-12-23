//! A native mode change replaces the entire pane process tree. Keep the
//! filtered launch exports in memory, not in the tmux server, argv or state.
//! The socket carries only a readiness byte; each handoff is unlinked by sh.
use super::{socket_name_from_tmux_env, RealCommandRunner};
use crate::direct_delivery::pi_pane::replay_identity;
use crate::lifecycle::carrier::birth_identity;
use crate::platform::argv::parent_pid;
use crate::structured::identity::peer;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(5);

fn refused() -> io::Error {
    io::Error::other("invalid Pi launch handoff")
}

fn ready(mut input: impl Read) -> io::Result<()> {
    let mut byte = [0];
    input.read_exact(&mut byte)?;
    (byte == [1]).then_some(()).ok_or_else(refused)
}

// Bind relative to the checked directory: a macOS TMPDIR plus the random
// filename can exceed the Unix socket path limit. Only the helper changes cwd.
#[doc(hidden)]
pub fn pi_launch_env(args: &[String]) -> io::Result<()> {
    let [mode, path] = args else {
        return Err(refused());
    };
    let path = Path::new(path);
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(refused)?;
    let dir = path.parent().ok_or_else(refused)?;
    let uid = unsafe { libc::geteuid() };
    let metadata = fs::symlink_metadata(dir)?;
    if name.len() != 32
        || !name.bytes().all(|b| b.is_ascii_hexdigit())
        || !dir.ends_with(format!("team-agent-spawn-{uid}"))
        || dir.canonicalize()? != dir
        || !metadata.is_dir()
        || metadata.uid() != uid
        || metadata.mode() & 0o7777 != 0o700
    {
        return Err(refused());
    }
    let socket = format!("{name}.sock");
    match mode.as_str() {
        "keep" => {
            let mut child = Command::new(std::env::current_exe()?)
                .args(["__pi-launch-env", "serve"])
                .arg(path)
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .stdout(Stdio::piped())
                .spawn()?;
            ready(child.stdout.take().ok_or_else(refused)?)
        }
        "serve" => {
            // The old shell and its process group go away on respawn-pane -k.
            if unsafe { libc::setsid() } < 0 {
                return Err(refused());
            }
            let cwd = std::env::current_dir()?;
            let mut file = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(path)?;
            let meta = file.metadata()?;
            if !meta.is_file()
                || meta.uid() != uid
                || meta.nlink() != 1
                || meta.mode() & 0o7777 != 0o600
            {
                return Err(refused());
            }
            let mut exports = Vec::new();
            file.read_to_end(&mut exports)?;
            drop(file);
            std::env::set_current_dir(dir)?;
            let listener = UnixListener::bind(&socket)?;
            let result = fs::set_permissions(&socket, fs::Permissions::from_mode(0o600))
                .and_then(|_| serve(&listener, &cwd, path, &exports));
            let _ = fs::remove_file(socket);
            result
        }
        "restore" => {
            std::env::set_current_dir(dir)?;
            let stream = UnixStream::connect(socket)?;
            stream.set_read_timeout(Some(TIMEOUT))?;
            ready(stream)
        }
        _ => Err(refused()),
    }
}

fn pane() -> io::Result<(String, u32)> {
    let socket = socket_name_from_tmux_env().ok_or_else(refused)?;
    let pane = std::env::var("TMUX_PANE").map_err(|_| refused())?;
    let out = RealCommandRunner.run_with_budget(
        &[
            "tmux".into(),
            "-S".into(),
            socket,
            "display-message".into(),
            "-p".into(),
            "-t".into(),
            pane.clone(),
            "#{pane_id}|#{pid}|#{pane_pid}".into(),
        ],
        Duration::from_secs(2),
    )?;
    let (endpoint, root) = out.stdout.trim().rsplit_once('|').ok_or_else(refused)?;
    let (id, server) = endpoint.split_once('|').ok_or_else(refused)?;
    if !out.success || pane != id {
        return Err(refused());
    }
    let birth = birth_identity(server.parse().map_err(|_| refused())?).ok_or_else(refused)?;
    Ok((
        format!("{endpoint}|{birth}"),
        root.parse().map_err(|_| refused())?,
    ))
}

fn serve(listener: &UnixListener, cwd: &Path, path: &Path, exports: &[u8]) -> io::Result<()> {
    let (endpoint, mut root) = pane()?;
    let mut birth = birth_identity(root).ok_or_else(refused)?;
    let launch = replay_identity(root, cwd).ok_or_else(refused)?;
    let mut poll = libc::pollfd {
        fd: listener.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    io::stdout().write_all(&[1])?;
    io::stdout().flush()?;
    let mut last_seen = Instant::now();
    loop {
        let n = unsafe { libc::poll(&mut poll, 1, 500) };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        if birth_identity(root).as_ref() == Some(&birth)
            && crate::platform::argv::argv_tokens(root)
                .and_then(|argv| argv.into_iter().nth(2))
                .is_some_and(|script| script.contains("__pi-launch-env"))
        {
            last_seen = Instant::now();
        } else if last_seen.elapsed() > TIMEOUT
            || (n == 0 && !pane().is_ok_and(|(current, _)| current == endpoint))
        {
            // A mode change preserves the pane. A stop removes it; don't
            // leave a keeper (or the private socket) behind for the grace period.
            return Ok(());
        }
        if n == 0 {
            continue;
        }
        let (mut stream, _) = listener.accept()?;
        // Only the helper in the provider subshell of the replacement root
        // can request a fresh handoff. Never trust a caller-supplied PID.
        let Some(parent) = peer(&stream).ok().and_then(parent_pid) else {
            continue;
        };
        let Ok((next_endpoint, next)) = pane() else {
            continue;
        };
        let Some(next_birth) = birth_identity(next) else {
            continue;
        };
        if endpoint != next_endpoint
            || (next == root && next_birth == birth)
            || parent_pid(parent) != Some(next)
            || replay_identity(next, cwd).as_ref() != Some(&launch)
        {
            continue;
        }
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)?;
        let result = file.write_all(exports).and_then(|_| stream.write_all(&[1]));
        if result.is_err() {
            let _ = fs::remove_file(path);
        }
        result?;
        root = next;
        birth = next_birth;
        last_seen = Instant::now();
    }
}
