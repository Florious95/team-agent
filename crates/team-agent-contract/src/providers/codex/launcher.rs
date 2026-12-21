//! The public `codex` on PATH is what runs, user wrappers included. The image
//! that route execs into is only a verification target. An npm launcher can
//! stay in Node or exec the native CLI in place. Observe the public version
//! probe, never guess or execute an inner installation path.
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Instant;
use crate::contract::{hooks::ReadBounds, plan::*, types::*};
use crate::host::{command::*, process::{child_image, fingerprint_file, fingerprint_open_file, resolve_cwd}, HostError, HostErrorKind};
use super::catalog::{probe_version, ProbeError, CATALOG_SOURCE, MAX_IMAGE};

/// `env` re-resolves its operand through the PATH this route exports, so the
/// interpreter is the same PATH's first native `node`, never a guessed one.
fn env_node_interpreter(head: &[u8]) -> bool {
    let line = head.split(|byte| *byte == b'\n').next().unwrap_or_default();
    let Some(line) = std::str::from_utf8(line).ok().and_then(|line| line.trim_end().strip_prefix("#!")) else { return false };
    let mut words = line.split_whitespace();
    matches!((words.next(), words.next(), words.next()), (Some(env), Some("node"), None)
        if env.starts_with('/') && Path::new(env).file_name().is_some_and(|name| name == "env"))
}
/// First engine selected by PATH, before any in-place npm launcher exec.
pub fn resolve_engine(command: &PublicCommand) -> Result<PathBuf, HostError> {
    initial_engine(command).map(|(path, _)| path)
}

fn initial_engine(command: &PublicCommand) -> Result<(PathBuf, bool), HostError> {
    for candidate in command.route() {
        let image = candidate.canonicalize().map_err(|error| HostError::io("Codex PATH route", error))?;
        let mut head = Vec::with_capacity(256);
        std::fs::File::open(&image).and_then(|file| file.take(256).read_to_end(&mut head))
            .map_err(|error| HostError::io("Codex PATH route image", error))?;
        if !head.starts_with(b"#!") { return Ok((image, false)); }
        if env_node_interpreter(&head) {
            return Ok((PublicCommand::resolve("node", &command.search_path)?.native_image()?, true));
        }
    }
    Err(HostError::new("Codex native image not on PATH after its wrappers", HostErrorKind::Unsupported))
}
/// One public command route and the native image it must exec into.
/// Metadata discovery stays a separate identity until this bridge.
#[derive(Clone)]
pub struct RuntimeInstallation {
    pub engine: PathBuf,
    pub native: NativeIdentity,
    command: PublicCommand,
    launcher_native: NativeIdentity,
    home: PathBuf,
}
impl RuntimeInstallation {
    pub fn home(&self) -> &Path { &self.home }
    /// The pane execs bare `codex` through this PATH; `engine` is never exec'd.
    pub fn launcher(&self) -> LaunchEntrypoint { self.command.launch_entrypoint(self.launcher_native.executable_sha256) }
    pub fn bind_catalog(&self, catalog: &CatalogObservation) -> Result<CatalogObservation, ContractError> {
        if !matches!(catalog.provider.as_str(), super::ID | super::APP_SERVER)
            || catalog.native != self.launcher_native
            || catalog.schema != CATALOG_SOURCE.schema
        {
            return Err(ContractError::Mismatch("Codex catalog/runtime installation"));
        }
        let mut result = catalog.clone(); result.native = self.native.clone(); Ok(result)
    }
}
/// Does not launch a model or inspect a credential store.
pub fn probe_runtime<R: CommandRunner>(command: &PublicCommand, home: &Path, runner: &mut R, bounds: ReadBounds) -> Result<RuntimeInstallation, ProbeError> {
    let started = Instant::now();
    let home = resolve_cwd(home)?.path;
    let (engine, npm) = initial_engine(command)?;
    let remaining = || bounds.deadline.saturating_sub(started.elapsed());
    let hash = fingerprint_file(&engine, MAX_IMAGE, remaining())?;
    let mut node = None;
    let mut native = None;
    let mut changed = false;
    let launcher_native = probe_version(command, ReadBounds { deadline: remaining(), ..bounds }, |request| {
        if !npm { return runner.run(request); }
        let receipt = runner.run_observed(request, &mut |pid| {
            let Some((birth, path, image)) = child_image(pid) else { return };
            let Some((owner, start)) = &node else {
                // Ignore earlier PATH wrappers, not a different process or a child of Node.
                if path == engine { node = Some((pid, birth)); }
                return;
            };
            if *owner != pid || *start != birth {
                changed = true;
            } else if let Some((final_path, _)) = &native {
                changed |= final_path != &path;
            } else if path != engine {
                if path.file_name() != Some(std::ffi::OsStr::new("codex")) {
                    changed = true;
                } else {
                    // Hold the observed image, not a pathname to reopen after the probe exits.
                    native = Some((path, File::open(image)));
                }
            }
        });
        changed |= node.as_ref().is_some_and(|(pid, _)| Some(*pid) != receipt.child_pid);
        receipt
    })?;
    if changed || fingerprint_file(&engine, MAX_IMAGE, remaining())? != hash {
        return Err(HostError::new("Codex updated during discovery", HostErrorKind::Conflict).into());
    }
    // Pin the final path and digest before spawn. Recovery and stop then use
    // the same strict native process receipt as a standalone installation.
    let (engine, hash) = if let Some((path, image)) = native {
        let mut image = image.map_err(|error| HostError::io("Codex probe image", error))?;
        (path, fingerprint_open_file(&mut image, MAX_IMAGE, remaining())?)
    } else { (engine, hash) };
    Ok(RuntimeInstallation { engine, command: command.clone(), home,
        native: NativeIdentity { harness: "codex".into(), ui: "tui".into(), executable_sha256: hash, ..launcher_native.clone() }, launcher_native })
}
