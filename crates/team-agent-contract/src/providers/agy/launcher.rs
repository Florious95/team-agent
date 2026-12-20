//! Metadata runs the public PATH entry. Runtime admission additionally observes
//! what that invocation launches, never an inferred installation directory.
use std::{
    fs::File,
    io::{Read, Seek},
    path::{Path, PathBuf},
    time::Instant,
};

pub use super::catalog::{parse_catalog, NativeCatalog, CATALOG_SOURCE};
use crate::contract::{hooks::ReadBounds, plan::*, types::*};
use crate::host::{
    command::*,
    process::{child_image, fingerprint_file, fingerprint_open_file},
    HostError, HostErrorKind,
};

pub(super) const MAX_IMAGE: u64 = 1024 * 1024 * 1024;
pub const METADATA_HARNESS: &str = "agy-launcher";
pub const METADATA_UI: &str = "metadata";

#[derive(Debug)]
pub enum ProbeError {
    Host(HostError),
    InvalidVersion(String),
    NativeExit {
        code: i32,
        stderr: String,
        stdout: String,
    },
}
impl From<HostError> for ProbeError {
    fn from(error: HostError) -> Self {
        if error.kind == HostErrorKind::Conflict {
            updated()
        } else {
            Self::Host(error)
        }
    }
}
impl std::fmt::Display for ProbeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Host(error) => std::fmt::Display::fmt(error, f),
            Self::InvalidVersion(value) => write!(f, "invalid agy version {value:?}"),
            Self::NativeExit {
                code,
                stderr,
                stdout,
            } => write!(f, "NativeExit({code}): stderr={stderr:?} stdout={stdout:?}"),
        }
    }
}
impl std::error::Error for ProbeError {}

fn excerpt(bytes: &[u8]) -> String {
    let s = String::from_utf8_lossy(&bytes[..bytes.len().min(256)]);
    s[..s.floor_char_boundary(256)].to_owned()
}
pub(super) fn command_failure(output: &CommandReceipt) -> ProbeError {
    match (output.end, output.exit_code) {
        (CommandEnd::Exited, Some(code)) if code != 0 => ProbeError::NativeExit {
            code,
            stderr: excerpt(&output.stderr),
            stdout: excerpt(&output.stdout),
        },
        _ => HostError::new("agy command", HostErrorKind::Command).into(),
    }
}
pub fn parse_version(bytes: &[u8]) -> Result<String, ProbeError> {
    let invalid = || ProbeError::InvalidVersion(excerpt(bytes));
    let version = std::str::from_utf8(bytes).map_err(|_| invalid())?.trim();
    let mut parts = version.split('.');
    if parts.clone().count() != 3
        || parts.any(|part| {
            part.is_empty()
                || (part.len() > 1 && part.starts_with('0'))
                || !part.bytes().all(|b| b.is_ascii_digit())
        })
    {
        return Err(invalid());
    }
    Ok(version.into())
}

pub(super) fn command(
    path: &Path,
    args: &[&str],
    cwd: Option<PathBuf>,
    bounds: ReadBounds,
) -> CommandRequest {
    CommandRequest {
        executable: path.into(),
        arguments: args.iter().map(|arg| (*arg).into()).collect(),
        cwd,
        environment: EnvironmentDelta {
            remove: Default::default(),
            set: Default::default(),
        },
        stdin: None,
        budget: bounds.deadline,
        limits: OutputLimits {
            stdout: bounds.max_output_bytes,
            stderr: bounds.max_output_bytes,
            stdin: 0,
        },
        reject_stdout: None,
    }
}
fn updated() -> ProbeError {
    ProbeError::Host(HostError::new(
        "agy updated during discovery",
        HostErrorKind::Conflict,
    ))
}
fn version_probe(
    command: &PublicCommand,
    bounds: ReadBounds,
    run: impl FnOnce(&CommandRequest) -> CommandReceipt,
) -> Result<NativeIdentity, ProbeError> {
    bounds
        .validate()
        .map_err(|_| HostError::new("agy probe bounds", HostErrorKind::Invalid))?;
    if command.name != "agy" || command.entry.file_name().is_none_or(|n| n != "agy") {
        return Err(HostError::new("agy public command", HostErrorKind::Invalid).into());
    }
    let started = Instant::now();
    let remaining = || bounds.deadline.saturating_sub(started.elapsed());
    let hash = fingerprint_file(&command.entry, MAX_IMAGE, remaining())?;
    let request = self::command(
        &command.entry,
        &["--version"],
        None,
        ReadBounds {
            deadline: remaining(),
            ..bounds
        },
    );
    if request.budget.is_zero() {
        return Err(HostError::new("agy version deadline", HostErrorKind::Deadline).into());
    }
    let output = run(&request);
    if !output.success()
        || output.elapsed > request.budget
        || output.stdout.len().max(output.stderr.len()) > bounds.max_output_bytes
    {
        return Err(command_failure(&output));
    }
    if fingerprint_file(&command.entry, MAX_IMAGE, remaining())? != hash {
        return Err(updated());
    }
    Ok(NativeIdentity {
        version: parse_version(&output.stdout)?,
        harness: METADATA_HARNESS.into(),
        ui: METADATA_UI.into(),
        platform: if cfg!(target_os = "macos") {
            Platform::MacOs
        } else if cfg!(target_os = "linux") {
            Platform::Linux
        } else {
            Platform::Windows
        },
        executable_sha256: hash,
    })
}
pub fn probe_launcher<R: CommandRunner>(
    command: &PublicCommand,
    runner: &mut R,
    bounds: ReadBounds,
) -> Result<NativeIdentity, ProbeError> {
    version_probe(command, bounds, |request| runner.run(request))
}

#[derive(Clone)]
pub struct RuntimeInstallation {
    pub engine: PathBuf,
    pub native: NativeIdentity,
    command: PublicCommand,
    launcher_native: NativeIdentity,
}
impl RuntimeInstallation {
    pub fn launcher(&self) -> LaunchEntrypoint {
        self.command
            .launch_entrypoint(self.launcher_native.executable_sha256)
    }
    pub fn bind_catalog(
        &self,
        catalog: &CatalogObservation,
    ) -> Result<CatalogObservation, ContractError> {
        if catalog.provider.as_str() != super::ID
            || catalog.native != self.launcher_native
            || catalog.schema != CATALOG_SOURCE.schema
        {
            return Err(ContractError::Mismatch("agy catalog/runtime installation"));
        }
        Ok(CatalogObservation {
            native: self.native.clone(),
            ..catalog.clone()
        })
    }
}

fn native_file(image: &Path) -> Option<File> {
    let mut file = File::open(image).ok()?;
    let mut head = [0; 2];
    file.read_exact(&mut head).ok()?;
    if &head == b"#!" {
        return None;
    }
    file.rewind().ok()?;
    Some(file)
}

#[cfg(target_os = "macos")]
fn descendant(parent: u32, depth: usize) -> Option<(PathBuf, File)> {
    use crate::host::process::{process_executable_path, process_parent_birth};
    use libproc::processes::{pids_by_type, ProcFilter};
    let children = pids_by_type(ProcFilter::ByParentProcess { ppid: parent }).ok()?;
    children.into_iter().find_map(|pid| {
        let (ppid, birth) = process_parent_birth(pid).ok()?;
        if ppid != parent {
            return None;
        }
        let path = process_executable_path(pid).ok()?;
        let result = if path.file_name()? == "antigravity" {
            let file = native_file(&path)?;
            (path, file)
        } else if depth > 1 {
            descendant(pid, depth - 1)?
        } else {
            return None;
        };
        (process_parent_birth(pid).ok()? == (parent, birth)).then_some(result)
    })
}

#[cfg(not(target_os = "macos"))]
fn descendant(_: u32, _: usize) -> Option<(PathBuf, File)> {
    None
}

pub fn probe_runtime<R: CommandRunner>(
    command: &PublicCommand,
    home: &Path,
    runner: &mut R,
    bounds: ReadBounds,
) -> Result<RuntimeInstallation, ProbeError> {
    require_absolute(home, "agy home")
        .map_err(|_| HostError::new("agy home", HostErrorKind::Invalid))?;
    let started = Instant::now();
    let remaining = || bounds.deadline.saturating_sub(started.elapsed());
    // The pane PID follows exec, not a fork. An account pool can stay in
    // that PID while a descendant supplies the Antigravity identity evidence.
    let mut fence = None;
    let mut evidence = None;
    let capture = |path, mut file: File| {
        (
            path,
            fingerprint_open_file(&mut file, MAX_IMAGE, remaining()),
        )
    };
    let launcher_native = version_probe(command, bounds, |request| {
        runner.run_observed(request, &mut |pid| {
            let Some((birth, path, handle)) = child_image(pid) else {
                return;
            };
            if fence.as_ref().is_some_and(|(prior, _)| prior == &path) {
                return;
            }
            let child = if evidence.is_none()
                && path.file_name().is_none_or(|name| name != "antigravity")
            {
                let Some(child) = descendant(pid, crate::host::process::MAX_NATIVE_PARENT_HOPS)
                else {
                    return;
                };
                Some(child)
            } else {
                None
            };
            let Some(file) = native_file(&handle) else {
                return;
            };
            if !matches!(child_image(pid), Some((b, p, _)) if b == birth && p == path) {
                return;
            }
            let image = capture(path, file);
            if evidence.is_none() {
                evidence = Some(match child {
                    Some((path, file)) => capture(path, file),
                    None => image.clone(),
                });
            }
            fence = Some(image);
        })
    })?;
    let (Some((engine, hash)), Some((product, product_hash))) = (fence, evidence) else {
        return Err(HostError::new(
            "Antigravity native image not observed behind its PATH entry",
            HostErrorKind::Unsupported,
        )
        .into());
    };
    let hash = hash?;
    let product_hash = product_hash?;
    if fingerprint_file(&engine, MAX_IMAGE, remaining())? != hash
        || (product != engine
            && fingerprint_file(&product, MAX_IMAGE, remaining())? != product_hash)
        || (product == engine && hash != product_hash)
    {
        return Err(updated());
    }
    Ok(RuntimeInstallation {
        engine,
        command: command.clone(),
        native: NativeIdentity {
            harness: "agy".into(),
            ui: "tui".into(),
            executable_sha256: hash,
            ..launcher_native.clone()
        },
        launcher_native,
    })
}
