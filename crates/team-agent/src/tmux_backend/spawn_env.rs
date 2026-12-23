//! Keep inherited values out of the tmux protocol and pane_start_command. The
//! pane sources a private one-shot file inside the provider's execution scope.

use super::*;

#[derive(Clone, Copy)]
pub(super) enum Invocation<'a> {
    Exec,
    Worker(&'a str),
    Leader(&'a str, Option<&'a Path>),
}

struct PrivateFile(PathBuf, bool);
impl Drop for PrivateFile {
    fn drop(&mut self) {
        if !self.1 {
            let _ = std::fs::remove_file(&self.0);
        }
    }
}

// Expire abandoned one-shot files, not pending slow logins or unrelated paths.
// Sweep off the transport path and coalesce concurrent starts in one process.
#[cfg(unix)]
fn sweep(root: PathBuf) {
    use std::sync::atomic::{AtomicBool, Ordering};
    static ACTIVE: AtomicBool = AtomicBool::new(false);
    if ACTIVE.swap(true, Ordering::Relaxed) {
        return;
    }
    if std::thread::Builder::new()
        .name("launch-env-gc".into())
        .spawn(move || {
            reap_expired(&root);
            ACTIVE.store(false, Ordering::Relaxed);
        })
        .is_err()
    {
        ACTIVE.store(false, Ordering::Relaxed);
    }
}

#[cfg(unix)]
fn reap_expired(root: &Path) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !name
            .to_str()
            .is_some_and(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            continue;
        }
        if std::fs::symlink_metadata(entry.path()).is_ok_and(|m| {
            m.is_file()
                && m.modified()
                    .ok()
                    .and_then(|t| t.elapsed().ok())
                    .is_some_and(|age| age >= Duration::from_secs(3600))
        }) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

#[cfg(unix)]
fn checked_root(candidate: &Path, uid: libc::uid_t) -> std::io::Result<PathBuf> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    // Use the checked canonical path in the pane too: macOS /var and /tmp
    // are symlinks, and TMPDIR can be relative to the operator's cwd.
    let temp = candidate.canonicalize()?;
    if temp.to_str().is_none() {
        return Err(std::io::Error::other("tmux temporary path is not UTF-8"));
    }
    let mut ancestor = PathBuf::new();
    for part in temp.components() {
        ancestor.push(part.as_os_str());
        let meta = std::fs::symlink_metadata(&ancestor)?;
        if !meta.is_dir()
            || (meta.uid() != uid && meta.uid() != 0)
            || (meta.mode() & 0o022 != 0 && meta.mode() & 0o1000 == 0)
        {
            return Err(std::io::Error::other("unsafe tmux temporary directory"));
        }
    }
    let root = temp.join(format!("team-agent-spawn-{uid}"));
    match std::fs::DirBuilder::new().mode(0o700).create(&root) {
        Ok(()) => (),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (),
        Err(e) => return Err(e),
    }
    let meta = std::fs::symlink_metadata(&root)?;
    if !meta.is_dir() || meta.uid() != uid || meta.mode() & 0o777 != 0o700 {
        return Err(std::io::Error::other("unsafe tmux launch directory"));
    }
    Ok(root)
}

#[cfg(unix)]
fn select_root(candidate: &Path, fallback: &Path) -> std::io::Result<PathBuf> {
    let uid = unsafe { libc::geteuid() };
    checked_root(candidate, uid).or_else(|_| checked_root(fallback, uid))
}

fn private_file() -> std::io::Result<(PrivateFile, std::fs::File)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let root = select_root(&std::env::temp_dir(), Path::new("/tmp"))?;
        let nonce = crate::station::seat_store::random_instance().map_err(std::io::Error::other)?;
        let path = root.join(nonce);
        sweep(root);
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        Ok((PrivateFile(path, false), file))
    }
    #[cfg(not(unix))]
    Err(std::io::Error::other(
        "private tmux launch environment requires Unix",
    ))
}

fn identifier(key: &str) -> bool {
    let mut bytes = key.bytes();
    bytes
        .next()
        .is_some_and(|c| c == b'_' || c.is_ascii_alphabetic())
        && bytes.all(|c| c == b'_' || c.is_ascii_alphanumeric())
}

// Only the initial spawn owns a private environment handoff and publication
// barrier. The live supervisor must expose the actual program, not sh -c
// ... exec "$@": a native mode change re-runs this script in the same pane.
// A replacement gets a fresh one-shot handoff from the same seat's memory
// keeper. The supervisor and its eventual inert tail never import the values.
fn direct_pi(argv: &[String], cwd: &Path, unset: &[String], file: Option<&Path>) -> Option<String> {
    let [sh, flag, wait, channel, executable, ..] = argv else {
        return None;
    };
    if sh != "sh" || flag != "-c" || wait != PUBLISH_WAIT || executable != "pi" {
        return None;
    }
    let pi = argv[4..]
        .iter()
        .map(|a| shell_quote(a))
        .collect::<Vec<_>>()
        .join(" ");
    let (bootstrap, load) = if let Some(path) = file {
        let key = format!("_ta_initial_{}", path.file_name()?.to_str()?);
        let source = shell_quote(&path.to_string_lossy());
        let helper = shell_quote(std::env::current_exe().ok()?.to_str()?);
        (
            format!("{key}=1 "),
            format!(
                r#"if [ -n "${{{key}-}}" ]; then {key}=keep; else {key}=restore; fi; {helper} __pi-launch-env "${key}" {source} || exit 126; {key}={source}; . "${key}" || exit 126; unset {key}; "#
            ),
        )
    } else {
        (String::new(), String::new())
    };
    let supervisor = worker_script(format!("( {load}exec {pi} )"), cwd, unset, "pi");
    Some(format!(
        r#"{} tmux -S "${{TMUX%%,*}}" wait-for {} && {bootstrap}exec sh -c {}"#,
        server_scrub(true, unset),
        shell_quote(channel),
        shell_quote(&supervisor),
    ))
}

pub(super) fn with_command<T>(
    kind: Invocation<'_>,
    argv: &[String],
    cwd: &Path,
    env: &BTreeMap<String, String>,
    unset: &[String],
    spawn: impl FnOnce(&str) -> Result<T, TransportError>,
) -> Result<T, TransportError> {
    if unset.iter().any(|key| !identifier(key)) {
        return Err(std::io::Error::other("invalid tmux environment key").into());
    }
    let mut values = env.iter()
        .filter(|(key, _)| !unset.contains(key) && !framework_identity(key))
        .peekable();
    let public = BTreeMap::new();
    let mut file = if values.peek().is_some() {
        let (guard, mut f) = private_file()?;
        // The shell opens the sourced file first; unlink before exporting any
        // values, using POSIX's utility search path rather than a fixed rm path.
        writeln!(
            f,
            "command -p rm -f {} || return 1",
            shell_quote(&guard.0.to_string_lossy())
        )?;
        for (key, value) in values {
            if !identifier(key) || value.contains('\0') {
                return Err(std::io::Error::other("invalid tmux environment entry").into());
            }
            writeln!(f, "export {key}={}", shell_quote(value))?;
        }
        Some(guard)
    } else {
        None
    };
    let path = file.as_ref().map(|f| f.0.as_path());
    // Wrappers keep an inert parent shell after the provider exits. Source the
    // file in its child only, so the tail cannot inherit the provider environment.
    let mut args = Vec::new();
    let wrapped = match (kind, path) {
        (Invocation::Worker(_) | Invocation::Leader(..), Some(path)) => {
            args.extend([
                "sh".into(),
                "-c".into(),
                ". \"$0\" && exec \"$@\"".into(),
                path.to_string_lossy().into_owned(),
            ]);
            args.extend_from_slice(argv);
            &args
        }
        _ => argv,
    };
    let direct = match kind {
        Invocation::Exec | Invocation::Worker("pi") => direct_pi(argv, cwd, unset, path),
        _ => None,
    };
    let cmd = direct.unwrap_or_else(|| match kind {
        Invocation::Exec => shell_command_with_env_file(argv, cwd, &public, unset, path),
        Invocation::Worker(label) => {
            worker_shell_wrapper_command(wrapped, cwd, &public, unset, label)
        }
        Invocation::Leader(label, None) => leader_shell_wrapper_command(wrapped, cwd, &public, unset, label),
        Invocation::Leader(label, Some(pipe)) => watched_leader_shell_wrapper(wrapped, cwd, &public, unset, label, Some(pipe)),
    });

    let result = spawn(&cmd)?;
    // Acknowledging pane creation does not imply the login shell is running.
    // Hand cleanup to the pane on success; pre-spawn errors retain the RAII guard.
    if let Some(f) = file.as_mut() {
        f.1 = true;
    }
    Ok(result)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    #[test]
    fn selects_only_roots_with_a_trusted_directory_chain() -> std::io::Result<()> {
        use std::os::unix::fs::{symlink, DirBuilderExt, PermissionsExt};
        let uid = unsafe { libc::geteuid() };
        // The base needs a trusted chain from `/`. `temp_dir()` can sit under a
        // group-writable ancestor (for example a shared volume), which
        // `checked_root` rightly refuses, so build under the production
        // fallback `/tmp` (sticky, therefore accepted) instead.
        let base = Path::new("/tmp").canonicalize()?.join(format!(
            "ta-root-test-{}",
            crate::station::seat_store::random_instance().map_err(std::io::Error::other)?
        ));
        std::fs::DirBuilder::new().mode(0o700).create(&base)?;
        let secure = base.join("safe 'temp' directory");
        std::fs::create_dir(&secure)?;
        let alias = base.join("alias");
        symlink(&secure, &alias)?;
        let leaf = format!("team-agent-spawn-{uid}");
        assert_eq!(select_root(&alias, &base)?, secure.join(&leaf));
        let unsafe_parent = base.join("untrusted");
        std::fs::create_dir(&unsafe_parent)?;
        std::fs::set_permissions(&unsafe_parent, std::fs::Permissions::from_mode(0o777))?;
        let candidate = unsafe_parent.join("nested");
        std::fs::create_dir(&candidate)?;
        assert_eq!(select_root(&candidate, &alias)?, secure.join(&leaf));
        assert!(select_root(&candidate, &unsafe_parent).is_err());
        assert!(!candidate.join(&leaf).exists());
        std::fs::remove_dir_all(base)
    }

    // Extract only the generated nonce; the shell-quoted temp path may contain spaces.
    fn launch_file(cmd: &str) -> PathBuf {
        let dir = format!("team-agent-spawn-{}", unsafe { libc::geteuid() });
        let (_, suffix) = cmd.split_once(&format!("{dir}/")).unwrap();
        let nonce = &suffix[..32];
        assert!(nonce.bytes().all(|b| b.is_ascii_hexdigit()));
        select_root(&std::env::temp_dir(), Path::new("/tmp"))
            .unwrap()
            .join(nonce)
    }

    #[test]
    fn small_environment_is_private_and_literal_too() {
        let value = "private ' quoted\n$HOME `literal`";
        let env = BTreeMap::from([
            ("TEST_PRIVATE".into(), value.into()),
            ("TEST_UNSET".into(), "ignored".into()),
        ]);
        let argv = [
            "/bin/sh".into(),
            "-c".into(),
            "test -z \"${TEST_UNSET+x}\" && printf %s \"$TEST_PRIVATE\"".into(),
        ];
        with_command(
            Invocation::Exec,
            &argv,
            Path::new("/"),
            &env,
            &["TEST_UNSET".into()],
            |cmd| {
                assert!(!cmd.contains("private ' quoted"));
                let path = launch_file(cmd);
                assert_eq!(std::fs::metadata(&path)?.mode() & 0o777, 0o600);
                let output = std::process::Command::new("/bin/sh")
                    .args(["-c", cmd])
                    .env("TEST_UNSET", "stale")
                    .output()?;
                assert!(output.status.success());
                assert_eq!(output.stdout, value.as_bytes());
                assert!(!path.exists());
                Ok(())
            },
        )
        .unwrap();
    }

    #[test]
    fn refused_spawn_removes_unconsumed_environment() {
        let mut path = PathBuf::new();
        let out = with_command(
            Invocation::Exec,
            &[],
            Path::new("/"),
            &BTreeMap::from([("X".into(), "x".into())]),
            &[],
            |cmd| {
                path = launch_file(cmd);
                assert!(path.is_file());
                Err::<(), _>(std::io::Error::other("spawn refused").into())
            },
        );
        assert!(out.is_err());
        assert!(!path.exists());
    }
}
