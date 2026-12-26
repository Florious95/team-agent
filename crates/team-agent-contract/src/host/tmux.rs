use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::PathBuf;
use std::time::Duration;

use super::clock::{remaining, Clock};
use super::command::{CommandEnd, CommandReceipt, CommandRequest, CommandRunner, OutputLimits};
use super::files::{fingerprint_materialized, DirectoryReceipt, FileReceipt, ScopedDirectory};
use super::process::{
    capture_executable_inputs, capture_process, capture_public_command, fingerprint_file, cwd_matches, sample_process,
    verify_executable_inputs, ProcessState,
};
use super::shell::{launch_script, quote};
use super::transport::*;
use super::{digest, digest_hex, HostError, HostErrorKind};
use crate::contract::delivery::{PasteMode, PhysicalKey, StepOutcome};
use crate::contract::descriptor::ProviderDescriptor;
use crate::contract::plan::{
    validate_launch_plan, EnvironmentDelta, LaunchPlan, MaterializeReceipt, ResolvedLaunch,
    ResourceWriteEffect,
};
use crate::contract::probe::ProcessAliveEvidence;

const FORMAT: &str = "#{session_id}\t#{window_id}\t#{pane_id}\t#{pane_pid}\t#{session_name}\t#{window_name}\t#{pane_dead}\t#{pane_dead_status}\t#{pane_in_mode}\t#{pane_mode}\t#{@tac_binding}\t#{pane_width}\t#{pane_height}";
const CONFIG: &[u8] = b"set-option -g default-shell /bin/sh\nset-window-option -g remain-on-exit on\nset-option -s exit-empty on\n";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HostLimits {
    pub command_output: OutputLimits,
    pub max_script_bytes: usize,
    pub max_capture_bytes: usize,
    pub max_payload_bytes: usize,
    pub max_executable_bytes: u64,
    pub poll_interval: Duration,
    pub columns: u16,
    pub rows: u16,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaneAddress {
    pub session: String,
    pub window: String,
    pub pane: String,
    /// tmux may omit the pid once a dead pane's pty has closed.
    pub pid: Option<u32>,
    pub session_name: String,
    pub window_name: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaneState {
    pub address: PaneAddress,
    pub dead: bool,
    pub exit_code: Option<i32>,
    pub mode: PaneMode,
    pub binding: String,
    pub columns: u16,
    pub rows: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaneMetadataStage {
    NewSession,
    Query,
}

/// Only the fixed metadata FORMAT response, never a pane capture or command/env.
/// At most 256 original bytes are retained, escaped to at most 1024 ASCII bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaneMetadataDiagnostic {
    pub stage: PaneMetadataStage,
    pub actual_fields: usize,
    pub output_bytes: usize,
    pub sample: String,
    pub truncated: bool,
}

impl std::fmt::Display for PaneMetadataDiagnostic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let stage = match self.stage {
            PaneMetadataStage::NewSession => "new-session",
            PaneMetadataStage::Query => "query",
        };
        write!(
            f,
            "stage={stage}; fields={}; bytes={}; sample=\"{}\"; truncated={}",
            self.actual_fields, self.output_bytes, self.sample, self.truncated
        )
    }
}

/// Identity-only diagnostics: no process argv, environment or pane contents.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoundProcessDiagnostic {
    pub expected_pid: u32,
    pub pane_dead: bool,
    pub require_alive: bool,
    /// None when the pane metadata rules out a match without sampling.
    pub sampled: Option<ProcessState>,
}

impl std::fmt::Display for BoundProcessDiagnostic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "stage=check-bound; expected_pid={}; pane_dead={}; require_alive={}; process_state={:?}",
            self.expected_pid, self.pane_dead, self.require_alive, self.sampled
        )
    }
}

fn check_bound_process(
    expected_pid: u32,
    pane_pid: Option<u32>,
    pane_dead: bool,
    require_alive: bool,
    sample: impl FnOnce() -> ProcessState,
) -> Result<(), HostError> {
    if pane_pid.is_some_and(|pid| pid != expected_pid) {
        return Err(HostError::new("tmux target changed", HostErrorKind::Ownership));
    }
    let required = match (pane_dead, require_alive, pane_pid) {
        (false, _, Some(_)) => Some(ProcessState::Alive),
        (false, _, None) | (true, true, _) => None,
        // Older tmux retains the matching pid on the dead pane.
        (true, false, Some(_)) => return Ok(()),
        (true, false, None) => Some(ProcessState::Exited),
    };
    let sampled = required.as_ref().map(|_| sample());
    if sampled.is_none() || sampled != required {
        let mut error = HostError::new(
            "native instance not alive or replaced",
            HostErrorKind::Unknown,
        );
        error.process = Some(Box::new(BoundProcessDiagnostic {
            expected_pid,
            pane_dead,
            require_alive,
            sampled,
        }));
        return Err(error);
    }
    Ok(())
}

fn directory_signature(owner: &DirectoryReceipt) -> String {
    let key = format!(
        "{}:{}:{}:{}:{}:{}",
        owner.owner.scope.as_str(),
        owner.owner.seat.as_str(),
        owner.owner.instance.as_str(),
        owner.owner.generation.0,
        owner.device,
        owner.inode
    );
    digest_hex(digest(key.as_bytes()))
}

fn numbered(value: &str, prefix: char) -> bool {
    value
        .strip_prefix(prefix)
        .is_some_and(|tail| !tail.is_empty() && tail.bytes().all(|byte| byte.is_ascii_digit()))
}

pub fn parse_pane(bytes: &[u8], stage: PaneMetadataStage) -> Result<PaneState, HostError> {
    let invalid = |operation| {
        let line = bytes.strip_suffix(b"\n").unwrap_or(bytes);
        let actual_fields = if line.is_empty() {
            0
        } else if line.contains(&b'\t') {
            line.split(|byte| *byte == b'\t').count()
        } else {
            line.windows(2).filter(|pair| *pair == b"\\t").count() + 1
        };
        HostError {
            operation,
            kind: HostErrorKind::Unknown,
            metadata: Some(PaneMetadataDiagnostic {
                stage,
                actual_fields,
                output_bytes: bytes.len(),
                sample: bytes[..bytes.len().min(256)]
                    .iter()
                    .flat_map(|byte| std::ascii::escape_default(*byte))
                    .map(char::from)
                    .collect(),
                truncated: bytes.len() > 256,
            }),
            process: None,
        }
    };
    let text = std::str::from_utf8(bytes).map_err(|_| invalid("tmux metadata encoding"))?;
    let line = text.strip_suffix('\n').unwrap_or(text);
    if line.is_empty() {
        return Err(invalid("tmux metadata empty output"));
    }
    // Preserve native field contents: prefer real TABs, otherwise accept the
    // escaped separator spelling. Never globally unescape or merge mixed frames.
    let fields: Vec<_> = if line.contains('\t') {
        line.split('\t').collect()
    } else {
        line.split(r"\t").collect()
    };
    if fields.len() != 13 {
        return Err(invalid("tmux metadata field count (expected 13)"));
    }
    // tmux 3.7c display-message exits zero for an absent %pane, returning
    // every format field empty. This is query evidence, never spawn success.
    if stage == PaneMetadataStage::Query && !line.contains(['\r', '\n'])
        && fields.iter().all(|field| field.trim().is_empty()) {
        let mut error = invalid("tmux pane absent");
        error.kind = HostErrorKind::PaneAbsent;
        return Err(error);
    }
    for (index, prefix, operation) in [
        (0, '$', "tmux metadata invalid session ID"),
        (1, '@', "tmux metadata invalid window ID"),
        (2, '%', "tmux metadata invalid pane ID"),
    ] {
        if !numbered(fields[index], prefix) {
            return Err(invalid(operation));
        }
    }
    let dead = match fields[6] {
        "0" => false,
        "1" => true,
        _ => return Err(invalid("tmux pane state")),
    };
    let pid = if dead && fields[3].is_empty() {
        None
    } else {
        Some(
            fields[3].parse::<u32>().ok().filter(|pid| *pid > 1)
                .ok_or_else(|| invalid("tmux pane pid"))?,
        )
    };
    let exit_code = if fields[7].is_empty() {
        None
    } else {
        Some(
            fields[7]
                .parse()
                .map_err(|_| invalid("tmux exit receipt"))?,
        )
    };
    let mode = match (fields[8], fields[9]) {
        ("0", "") => PaneMode::Normal,
        ("1", "copy-mode") => PaneMode::Copy,
        ("1", "view-mode") => PaneMode::View,
        (_, name) => PaneMode::Unknown(name.to_string()),
    };
    let columns = fields[11]
        .parse::<u16>()
        .ok()
        .filter(|n| *n > 0)
        .ok_or_else(|| invalid("pane columns"))?;
    let rows = fields[12]
        .parse::<u16>()
        .ok()
        .filter(|n| *n > 0)
        .ok_or_else(|| invalid("pane rows"))?;
    Ok(PaneState {
        address: PaneAddress {
            session: fields[0].into(),
            window: fields[1].into(),
            pane: fields[2].into(),
            pid,
            session_name: fields[4].into(),
            window_name: fields[5].into(),
        },
        dead,
        exit_code,
        mode,
        binding: fields[10].into(),
        columns,
        rows,
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpawnReceipt {
    pub target: Option<TargetReceipt>,
    pub pane: Option<PaneAddress>,
    pub files: Vec<FileReceipt>,
    pub may_have_spawned: bool,
    pub observed_exit_code: Option<i32>,
    pub problem: Option<HostError>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CloseReceipt {
    pub pane_close: ActionResult,
    pub native: ProcessState,
    pub socket_cleanup: ActionResult,
    pub socket_preserved: bool,
    pub shared_endpoint: bool,
}

// A failed query or zero sessions is not a no-listener witness. This exact,
// endpoint-bound diagnostic comes from the no-autostart (-N) native client.
// No generic error/timeout is accepted.
fn confirms_no_server(receipt: &CommandReceipt, endpoint: &std::path::Path) -> bool {
    receipt.end == CommandEnd::Exited && receipt.exit_code == Some(1)
        && receipt.child_reaped && receipt.stdout.is_empty()
        && endpoint.to_str().is_some_and(|path| receipt.stderr == format!("no server running on {path}\n").as_bytes())
}

/// Read-only, bounded observation of a shared server. A stale socket is not
/// proof of a live server, and an arbitrary client failure is not proof of death.
pub fn shared_server_absent(
    tmux: &std::path::Path,
    endpoint: &std::path::Path,
    runner: &mut impl CommandRunner,
    budget: Duration,
    limits: OutputLimits,
) -> Result<bool, HostError> {
    match std::fs::symlink_metadata(endpoint) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(true),
        Err(error) => return Err(HostError::io("shared server socket", error)),
        Ok(_) => {},
    }
    let receipt = runner.run(&CommandRequest {
        executable: tmux.to_path_buf(),
        arguments: vec!["-u".into(), "-S".into(), endpoint.as_os_str().to_owned(),
            "-N".into(), "list-sessions".into()],
        cwd: None,
        environment: EnvironmentDelta { remove: BTreeSet::new(), set: BTreeMap::new() },
        stdin: None,
        budget,
        limits,
        reject_stdout: None,
    });
    if confirms_no_server(&receipt, endpoint) { return Ok(true); }
    if receipt.success() { return Ok(false); }
    Err(command_error(&receipt, "shared server observation"))
}

/// A different owned socket at the same path is not the recorded shared server.
/// Metadata only: this never connects to, probes, or acts on the replacement.
pub(crate) fn shared_endpoint_replaced(endpoint: &std::path::Path, recorded: (u64, u64)) -> Result<bool, HostError> {
    #[cfg(not(unix))]
    {
        let _ = (endpoint, recorded);
        Err(HostError::new("shared socket identity", HostErrorKind::Unsupported))
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};
        crate::contract::types::require_absolute(endpoint, "workspace tmux endpoint")
            .map_err(|_| HostError::new("workspace tmux endpoint", HostErrorKind::Invalid))?;
        let metadata = match std::fs::symlink_metadata(endpoint) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(HostError::io("shared socket identity", error)),
            Ok(metadata) => metadata,
        };
        if !metadata.file_type().is_socket() || metadata.uid() != nix::unistd::geteuid().as_raw() {
            return Err(HostError::new("shared socket owner", HostErrorKind::Ownership));
        }
        let parent = endpoint.parent().ok_or_else(|| HostError::new("workspace socket parent", HostErrorKind::Invalid))?;
        if parent.canonicalize().map_err(|e| HostError::io("workspace socket parent", e))? != parent {
            return Err(HostError::new("workspace socket parent changed", HostErrorKind::Ownership));
        }
        let directory = std::fs::symlink_metadata(parent).map_err(|e| HostError::io("workspace socket parent", e))?;
        if !directory.is_dir() || directory.uid() != nix::unistd::geteuid().as_raw() || directory.mode() & 0o777 != 0o700 {
            return Err(HostError::new("workspace socket parent ownership", HostErrorKind::Ownership));
        }
        Ok((metadata.dev(), metadata.ino()) != recorded)
    }
}

/// After a close may have executed, observe only: reparenting/exit races do not
/// grant authority for another action, nor prove exit. Keep the original budget.
pub(crate) fn observe_native_exit(
    close_outcome: StepOutcome,
    clock: &dyn Clock,
    deadline: Duration,
    poll_interval: Duration,
    mut sample: impl FnMut() -> ProcessState,
) -> ProcessState {
    let mut native = sample();
    while close_outcome != StepOutcome::NoEffect && native != ProcessState::Exited {
        let Some(left) = remaining(clock, deadline) else {
            break;
        };
        clock.sleep(poll_interval.min(left));
        native = sample();
    }
    native
}

/// Root-authorized workspace topology, not a discovered ambient server. Existing
/// sockets/sessions must carry the metadata sampled by the owning root caller.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SharedTmux {
    /// Fresh workspace/parent-team identity authorized by the root caller.
    /// Restored hosts do not mint identities or spawn another target.
    pub caller: Option<(PathBuf, String)>,
    pub endpoint: PathBuf,
    pub socket: Option<(u64, u64)>,
    pub session_name: String,
    pub session: Option<String>,
}

fn target_binding(directory: &DirectoryReceipt, device: u64, inode: u64, shared: Option<&std::path::Path>, created_session: bool) -> String {
    let signature = directory_signature(directory);
    let key = match shared {
        Some(endpoint) => format!("shared-v1:{signature}:{device}:{inode}:{created_session}:{}", endpoint.display()),
        None => format!("{signature}:{device}:{inode}"),
    };
    digest_hex(digest(key.as_bytes()))
}

/// Owns a generation's directory and pane. A workspace server is borrowed;
/// historical private endpoints retain their original exclusive cleanup policy.
pub struct TmuxHost<R: CommandRunner> {
    directory: ScopedDirectory,
    executable: PathBuf,
    endpoint: PathBuf,
    shared: Option<SharedTmux>,
    limits: HostLimits,
    runner: R,
    target: Option<TargetReceipt>,
    stop_scope: bool,
    sequence: u64,
    buffers: BTreeMap<String, PasteMode>,
}

impl<R: CommandRunner> TmuxHost<R> {
    pub fn new(
        directory: ScopedDirectory,
        executable: PathBuf,
        limits: HostLimits,
        runner: R,
    ) -> Result<Self, HostError> {
        let endpoint = directory.path().join("tmux.sock");
        Self::at_endpoint(directory, executable, limits, runner, endpoint)
    }

    fn at_endpoint(
        directory: ScopedDirectory,
        executable: PathBuf,
        limits: HostLimits,
        runner: R,
        endpoint: PathBuf,
    ) -> Result<Self, HostError> {
        crate::contract::types::require_absolute(&executable, "tmux executable")
            .map_err(|_| HostError::new("tmux executable", HostErrorKind::Invalid))?;
        directory.check_live()?;
        // Validate the actual socket, not a hypothetical socket inside durable
        // resource storage. Private hosts still use <directory>/tmux.sock.
        // macOS sockaddr_un is the smaller boundary; no fallback to a shared/default endpoint.
        if endpoint.as_os_str().as_encoded_bytes().len() >= 104
            || endpoint.to_str().is_none()
            || limits.poll_interval.is_zero()
            || limits.max_script_bytes == 0
            || limits.max_payload_bytes == 0
            || limits.max_capture_bytes == 0
            || limits.max_executable_bytes == 0
            || !(10..=1000).contains(&limits.columns)
            || !(5..=500).contains(&limits.rows)
        {
            return Err(HostError::new(
                "tmux host limits/endpoint",
                HostErrorKind::Invalid,
            ));
        }
        Ok(Self {
            directory,
            executable,
            endpoint,
            shared: None,
            limits,
            runner,
            target: None,
            stop_scope: false,
            sequence: 0,
            buffers: BTreeMap::new(),
        })
    }
    /// Reopen only a supervisor-persisted receipt, never a discovered pane or
    /// caller-supplied PID. The private directory, socket inode, pane binding,
    /// dimensions and native birth/image are checked before returning authority.
    /// Dead panes are retained so lifecycle teardown can observe their exit.
    pub fn restore_owned(
        target: TargetReceipt,
        executable: PathBuf,
        limits: HostLimits,
        runner: R,
        clock: &dyn Clock,
        deadline: Duration,
    ) -> Result<Self, HostError> {
        Self::restore_scoped(target, executable, limits, runner, clock, deadline, false)
    }

    /// Validate an incumbent before a planned stop without exposing a delivery handle.
    pub fn preflight_stop(
        target: &TargetReceipt, executable: PathBuf, limits: HostLimits, runner: R,
        clock: &dyn Clock, deadline: Duration,
    ) -> Result<(), HostError> {
        Self::restore_scoped(target.clone(), executable, limits, runner, clock, deadline, true)?
            .check_bound(target, clock, deadline, true)?;
        Ok(())
    }

    pub(crate) fn restore_scoped(
        target: TargetReceipt, executable: PathBuf, limits: HostLimits, runner: R,
        clock: &dyn Clock, deadline: Duration, stop_scope: bool,
    ) -> Result<Self, HostError> {
        let directory = ScopedDirectory::reopen(target.directory.clone())?;
        let mut host = if target.shared_endpoint {
            Self::new_shared(directory, executable, limits, runner, SharedTmux {
                endpoint: target.endpoint.clone(),
                socket: Some((target.socket_device, target.socket_inode)),
                session_name: "restored".into(), session: Some(target.session.clone()), caller: None,
            })?
        } else { Self::new(directory, executable, limits, runner)? };
        let binding = target_binding(&target.directory, target.socket_device, target.socket_inode,
            target.shared_endpoint.then_some(target.endpoint.as_path()), target.created_session);
        if target.endpoint != host.endpoint
            || target.binding != binding
            || !cwd_matches(&target.cwd)?
        {
            return Err(HostError::new(
                "persisted target identity",
                HostErrorKind::Ownership,
            ));
        }
        host.target = Some(target.clone());
        host.stop_scope = stop_scope;
        host.check_bound(&target, clock, deadline, false)?;
        Ok(host)
    }

    pub fn new_shared(
        directory: ScopedDirectory,
        executable: PathBuf,
        limits: HostLimits,
        runner: R,
        shared: SharedTmux,
    ) -> Result<Self, HostError> {
        crate::contract::types::require_absolute(&shared.endpoint, "workspace tmux endpoint")
            .map_err(|_| HostError::new("workspace tmux endpoint", HostErrorKind::Invalid))?;
        if shared.endpoint == directory.path().join("tmux.sock") || shared.endpoint.to_str().is_none()
            || shared.endpoint.as_os_str().as_encoded_bytes().len() >= 104
            || shared.session_name.is_empty() || shared.session_name.chars().any(|c| c.is_control() || c == ':')
            || shared.session.as_ref().is_some_and(|session| !numbered(session, '$'))
        {
            return Err(HostError::new("workspace tmux topology", HostErrorKind::Invalid));
        }
        let parent = shared.endpoint.parent().ok_or_else(|| HostError::new("workspace socket parent", HostErrorKind::Invalid))?;
        if parent.canonicalize().map_err(|e| HostError::io("workspace socket parent", e))? != parent {
            return Err(HostError::new("workspace socket parent changed", HostErrorKind::Ownership));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let metadata = std::fs::symlink_metadata(parent).map_err(|e| HostError::io("workspace socket parent", e))?;
            if !metadata.is_dir() || metadata.uid() != nix::unistd::geteuid().as_raw() || metadata.mode() & 0o777 != 0o700 {
                return Err(HostError::new("workspace socket parent ownership", HostErrorKind::Ownership));
            }
        }
        let mut host = Self::at_endpoint(directory, executable, limits, runner, shared.endpoint.clone())?;
        let actual = match host.socket_identity() {
            Ok(identity) => Some(identity),
            Err(error) if error.kind == HostErrorKind::Io(std::io::ErrorKind::NotFound) => None,
            Err(error) => return Err(error),
        };
        if actual != shared.socket || (shared.session.is_some() && actual.is_none()) {
            return Err(HostError::new("workspace socket changed", HostErrorKind::Ownership));
        }
        host.shared = Some(shared);
        Ok(host)
    }

    pub fn directory(&self) -> &ScopedDirectory {
        &self.directory
    }
    pub fn runner_mut(&mut self) -> &mut R {
        &mut self.runner
    }
    pub fn target(&self) -> Option<&TargetReceipt> {
        self.target.as_ref()
    }

    fn command(
        &mut self,
        arguments: Vec<OsString>,
        stdin: Option<Vec<u8>>,
        clock: &dyn Clock,
        deadline: Duration,
    ) -> Result<CommandReceipt, HostError> {
        self.directory.check_live()?;
        let budget = remaining(clock, deadline)
            .ok_or_else(|| HostError::new("tmux deadline", HostErrorKind::Deadline))?;
        // This is a UTF-8 machine protocol, independent of the caller's locale.
        // Without -u, tmux sanitizes TABs to '_' when TMUX/UTF-8 locale are absent.
        let mut argv = vec![
            OsString::from("-u"),
            OsString::from("-S"),
            self.endpoint.as_os_str().to_owned(),
        ];
        argv.extend(arguments);
        let result = self.runner.run(&CommandRequest {
            executable: self.executable.clone(),
            arguments: argv,
            cwd: None,
            environment: EnvironmentDelta {
                remove: if self.shared.is_some() { BTreeSet::new() }
                    else { BTreeSet::from(["TMUX".into(), "TMUX_PANE".into()]) },
                set: BTreeMap::new(),
            },
            stdin,
            budget,
            limits: self.limits.command_output,
            reject_stdout: None,
        });
        Ok(result)
    }

    fn query_pane(
        &mut self,
        pane: &str,
        clock: &dyn Clock,
        deadline: Duration,
    ) -> Result<PaneState, HostError> {
        if !numbered(pane, '%') {
            return Err(HostError::new("tmux pane id", HostErrorKind::Invalid));
        }
        let result = self.command(
            vec![
                "display-message".into(),
                "-p".into(),
                "-t".into(),
                pane.into(),
                FORMAT.into(),
            ],
            None,
            clock,
            deadline,
        )?;
        if !result.success() {
            return Err(command_error(&result, "tmux pane query"));
        }
        parse_pane(&result.stdout, PaneMetadataStage::Query)
    }

    fn socket_identity(&self) -> Result<(u64, u64), HostError> {
        #[cfg(not(unix))]
        {
            Err(HostError::new("tmux socket", HostErrorKind::Unsupported))
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::{FileTypeExt, MetadataExt};
            let metadata = std::fs::symlink_metadata(&self.endpoint)
                .map_err(|e| HostError::io("tmux socket", e))?;
            if !metadata.file_type().is_socket()
                || metadata.uid() != nix::unistd::geteuid().as_raw()
            {
                return Err(HostError::new(
                    "tmux socket owner",
                    HostErrorKind::Ownership,
                ));
            }
            Ok((metadata.dev(), metadata.ino()))
        }
    }

    fn check_bound(
        &mut self,
        target: &TargetReceipt,
        clock: &dyn Clock,
        deadline: Duration,
        require_alive: bool,
    ) -> Result<PaneState, HostError> {
        if self.target.as_ref() != Some(target)
            || target.directory != *self.directory.receipt()
            || target.endpoint != self.endpoint
            || self.socket_identity()? != (target.socket_device, target.socket_inode)
        {
            return Err(HostError::new(
                "tmux target binding",
                HostErrorKind::Ownership,
            ));
        }
        let pane = self.query_pane(&target.pane, clock, deadline)?;
        if pane.address.session != target.session
            || pane.address.window != target.window
            || pane.address.pane != target.pane
            // Geometry is an observation, not part of the owned pane identity.
            || pane.binding != target.binding
        {
            return Err(HostError::new(
                "tmux target changed",
                HostErrorKind::Ownership,
            ));
        }
        let relay = crate::providers::owned_relay_worker(target.provider.as_str());
        if relay && !pane.dead {
            let parent = target.process.parent;
            let grant = std::fs::read(target.directory.path.join("relay-grant"))
                .ok()
                .and_then(|v| serde_json::from_slice::<serde_json::Value>(&v).ok())
                .ok_or_else(|| HostError::new("relay grant", HostErrorKind::Ownership))?;
            let identity = super::process::process_parent_birth(parent).ok();
            if identity
                .as_ref()
                .is_none_or(|(_, birth)| grant["observation"]["birth_identity"] != birth.as_str())
                || grant["observation"]["binding"] != target.binding
                || grant["observation"]["pane_pid"] != parent
                || super::process::process_parent_birth(target.process.identity.pid)
                    .ok()
                    .is_none_or(|(p, _)| p != parent)
            {
                return Err(HostError::new("relay replaced", HostErrorKind::Ownership));
            }
        }
        check_bound_process(
            if relay {target.process.parent}else{target.process.identity.pid},
            pane.address.pid,
            pane.dead,
            require_alive,
            || if self.stop_scope { super::process::sample_for_stop(&target.process) }
               else { sample_process(&target.process) },
        )?;
        Ok(pane)
    }

    pub fn spawn_owned(
        &mut self,
        descriptor: &ProviderDescriptor,
        resolved: &ResolvedLaunch,
        plan: &LaunchPlan,
        materialized: &MaterializeReceipt,
        clock: &dyn Clock,
        deadline: Duration,
    ) -> SpawnReceipt {
        self.spawn_owned_observed(descriptor, resolved, plan, materialized, clock, deadline, &mut |_| Ok(()))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn spawn_owned_observed(
        &mut self,
        descriptor: &ProviderDescriptor,
        resolved: &ResolvedLaunch,
        plan: &LaunchPlan,
        materialized: &MaterializeReceipt,
        clock: &dyn Clock,
        deadline: Duration,
        observe: &mut dyn FnMut(&SpawnObservation) -> Result<(), HostError>,
    ) -> SpawnReceipt {
        let mut receipt = SpawnReceipt {
            target: None,
            pane: None,
            files: Vec::new(),
            may_have_spawned: false,
            observed_exit_code: None,
            problem: None,
        };
        match self.spawn_inner(
            descriptor,
            resolved,
            plan,
            materialized,
            clock,
            deadline,
            &mut receipt,
            observe,
        ) {
            Ok(target) => {
                self.target = Some(target.clone());
                receipt.target = Some(target);
            }
            Err(error) => receipt.problem = Some(error),
        }
        receipt
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_inner(
        &mut self,
        descriptor: &ProviderDescriptor,
        resolved: &ResolvedLaunch,
        plan: &LaunchPlan,
        materialized: &MaterializeReceipt,
        clock: &dyn Clock,
        deadline: Duration,
        receipt: &mut SpawnReceipt,
        observe: &mut dyn FnMut(&SpawnObservation) -> Result<(), HostError>,
    ) -> Result<TargetReceipt, HostError> {
        validate_launch_plan(descriptor, resolved, plan)
            .map_err(|_| HostError::new("launch contract", HostErrorKind::Invalid))?;
        if matches!(plan.expected_session, crate::contract::plan::ExpectedSession::PendingAllocation) {
            return Err(HostError::new("native session allocation required", HostErrorKind::Ownership));
        }
        self.directory.check_live()?;
        let mut inputs = capture_executable_inputs(
            &plan.executable_inputs,
            self.limits.max_executable_bytes,
            remaining(clock, deadline).ok_or_else(|| HostError::new("interpreter input deadline", HostErrorKind::Deadline))?,
        )?;
        inputs.push(capture_public_command(&plan.launcher,
            self.limits.max_executable_bytes,
            remaining(clock, deadline).ok_or_else(|| HostError::new("launch entry deadline", HostErrorKind::Deadline))?,
        )?);
        if self.target.is_some()
            || self.directory.receipt().owner != resolved.request().identity
            || !self
                .directory
                .path()
                .starts_with(&resolved.request().paths.runtime_root)
            || plan.cwd != resolved.request().paths.cwd.path || !cwd_matches(&resolved.request().paths.cwd)?
        {
            return Err(HostError::new("spawn scope/cwd", HostErrorKind::Ownership));
        }
        if let Some(shared) = self.shared.clone() {
            let actual = match self.socket_identity() {
                Ok(identity) => Some(identity),
                Err(error) if error.kind == HostErrorKind::Io(std::io::ErrorKind::NotFound) => None,
                Err(error) => return Err(error),
            };
            if actual != shared.socket {
                return Err(HostError::new("workspace socket changed before spawn", HostErrorKind::Ownership));
            }
            if let Some(session) = &shared.session {
                let observed = self.command(vec!["display-message".into(), "-p".into(), "-t".into(),
                    session.clone().into(), "#{session_id}:#{session_name}".into()], None, clock, deadline)?;
                if !observed.success() || observed.stdout != format!("{session}:{}\n", shared.session_name).as_bytes()
                    || self.socket_identity()? != shared.socket.ok_or_else(|| HostError::new("workspace socket missing", HostErrorKind::Ownership))?
                {
                    return Err(HostError::new("workspace session changed before spawn", HostErrorKind::Ownership));
                }
            }
        } else {
            match std::fs::symlink_metadata(&self.endpoint) {
                Ok(_) => return Err(HostError::new("existing endpoint is not adopted", HostErrorKind::Conflict)),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {},
                Err(error) => return Err(HostError::io("endpoint preflight", error)),
            }
        }
        let candidate = resolved
            .request()
            .paths
            .candidate
            .canonicalize()
            .map_err(|e| HostError::io("candidate path", e))?;
        let candidate_sha256 = fingerprint_file(
            &candidate,
            self.limits.max_executable_bytes,
            remaining(clock, deadline)
                .ok_or_else(|| HostError::new("spawn deadline", HostErrorKind::Deadline))?,
        )?;
        let budget = remaining(clock, deadline)
            .ok_or_else(|| HostError::new("spawn deadline", HostErrorKind::Deadline))?;
        if fingerprint_file(&plan.executable, self.limits.max_executable_bytes, budget)?
            != resolved.request().native.executable_sha256
        {
            return Err(HostError::new(
                "native executable fingerprint",
                HostErrorKind::Ownership,
            ));
        }
        for request in &plan.materialization {
            let shared = descriptor.teardown.resources.iter().any(|policy| policy.kind == request.kind
                && policy.disposition == crate::contract::descriptor::ResourceDisposition::SharedEntry);
            let expected = digest(&request.contents);
            let found = materialized.resources.iter().find(|resource| {
                resource.path == request.path
                    && resource.kind == request.kind
                    && resource.owner == request.owner
                    && resource.exclusive != shared
                    && (resource.disposition == crate::contract::descriptor::ResourceDisposition::SharedEntry) == shared
                    && resource.write_effect
                        == (ResourceWriteEffect::Written {
                            bytes_sha256: expected,
                        })
            });
            if found.is_none() {
                return Err(HostError::new(
                    "materialization receipt",
                    HostErrorKind::Ownership,
                ));
            }
            let budget = remaining(clock, deadline)
                .ok_or_else(|| HostError::new("spawn deadline", HostErrorKind::Deadline))?;
            if shared {
                super::materialize::verify_shared_entry(request)?;
            } else if fingerprint_materialized(&request.path, self.limits.max_script_bytes as u64, budget)?
                != expected
            {
                return Err(HostError::new(
                    "materialized bytes changed",
                    HostErrorKind::Conflict,
                ));
            }
        }
        // Inspect names only; values are neither used nor logged. HOME/XDG/auth settings
        // are preserved. New scope identity comes only from the admitted workspace binding.
        let mut inherited_identity_keys = BTreeSet::new();
        for (key, _) in std::env::vars_os() {
            if key.as_encoded_bytes().starts_with(b"TEAM_AGENT_") {
                inherited_identity_keys.insert(key.into_string().map_err(|_| {
                    HostError::new("inherited identity key encoding", HostErrorKind::Invalid)
                })?);
            }
        }
        let relay = crate::providers::owned_relay_worker(descriptor.identity.id);
        let mut session = None;
        let script = if relay {
            let mut native;
            let argv = if crate::providers::structured_leaf(descriptor.identity.id).is_some() {
                native = plan.clone();
                session = Some(native.arguments.first().and_then(|a| a.to_str())
                    .and_then(|s| serde_json::from_str::<crate::providers::Session>(s).ok())
                    .ok_or_else(|| HostError::new("relay session", HostErrorKind::Invalid))?);
                native.arguments.remove(0);
                &native
            } else {
                plan
            };
            super::shell::launch_with_relay(
                argv,
                &inherited_identity_keys,
                Some((&candidate, &self.directory.receipt().path)),
            )?
        } else {
            launch_script(plan, &inherited_identity_keys)?
        };
        if script.len() > self.limits.max_script_bytes {
            return Err(HostError::new(
                "launch script limit",
                HostErrorKind::Invalid,
            ));
        }
        let files = if self.shared.is_some() { vec![("launch.sh", script.as_slice())] }
            else { vec![("tmux.conf", CONFIG), ("launch.sh", script.as_slice())] };
        for (name, bytes) in files {
            match self.directory.create_file(name, bytes) {
                Ok(file) => receipt.files.push(file),
                Err(failure) => {
                    if let Some(file) = failure.possible {
                        receipt.files.push(file);
                    }
                    return Err(failure.error);
                }
            }
        }
        let signature = directory_signature(self.directory.receipt());
        let session_name = self.shared.as_ref().map(|shared| shared.session_name.clone())
            .unwrap_or_else(|| format!("tac-{}", &signature[..24]));
        let mut shell = Vec::new();
        if self.shared.is_some() {
            // Only this new window is configured, before it execs the native
            // image. Never load per-seat global config into a borrowed server.
            // Pin the shared window to the seat name; the native CLI owns the pane title.
            for (option, value) in [("remain-on-exit", "on"), ("window-size", "manual")] {
                shell.extend(quote(self.executable.as_os_str())?);
                shell.extend_from_slice(b" -S "); shell.extend(quote(self.endpoint.as_os_str())?);
                shell.extend_from_slice(b" set-window-option -t \"$TMUX_PANE\" ");
                shell.extend_from_slice(option.as_bytes()); shell.push(b' ');
                shell.extend_from_slice(value.as_bytes()); shell.extend_from_slice(b" || exit 126; ");
            }
            shell.extend(quote(self.executable.as_os_str())?);
            shell.extend_from_slice(b" -S "); shell.extend(quote(self.endpoint.as_os_str())?);
            shell.extend_from_slice(format!(" resize-window -t \"$TMUX_PANE\" -x {} -y {} || exit 126; ", self.limits.columns, self.limits.rows).as_bytes());
        }
        shell.extend_from_slice(b"exec /bin/sh ");
        shell.extend(quote(self.directory.path().join("launch.sh").as_os_str())?);
        #[cfg(unix)]
        let shell = {
            use std::os::unix::ffi::OsStringExt;
            OsString::from_vec(shell)
        };
        #[cfg(not(unix))]
        let shell = OsString::from(
            String::from_utf8(shell)
                .map_err(|_| HostError::new("host platform", HostErrorKind::Unsupported))?,
        );
        let mut arguments = if let Some(shared) = &self.shared {
            if let Some(session) = &shared.session {
                vec!["new-window".into(), "-d".into(), "-t".into(), session.clone().into(), "-n".into(), resolved.request().identity.seat.as_str().into()]
            } else {
                vec!["new-session".into(), "-d".into(), "-s".into(), session_name.clone().into(), "-n".into(), resolved.request().identity.seat.as_str().into(),
                    "-x".into(), self.limits.columns.to_string().into(), "-y".into(), self.limits.rows.to_string().into()]
            }
        } else {
            vec!["-f".into(), self.directory.path().join("tmux.conf").into_os_string(),
                "new-session".into(), "-d".into(), "-s".into(), session_name.clone().into(),
                "-x".into(), self.limits.columns.to_string().into(), "-y".into(), self.limits.rows.to_string().into()]
        };
        arguments.extend(["-P".into(), "-F".into(), FORMAT.into(), shell]);
        let result = self.command(arguments, None, clock, deadline)?;
        receipt.may_have_spawned = result.may_have_executed();
        if !result.success() {
            return Err(command_error(&result, "tmux spawn"));
        }
        let initial = parse_pane(&result.stdout, PaneMetadataStage::NewSession)?;
        receipt.pane = Some(initial.address.clone());
        // The returned window id is the ownership key. Its display name belongs
        // to tmux and the native CLI, so a rename cannot fail this spawn.
        if initial.address.session_name != session_name
            || initial.address.window.is_empty()
            || self.shared.as_ref().and_then(|shared| shared.session.as_ref()).is_some_and(|session| session != &initial.address.session)
        {
            return Err(HostError::new(
                "returned spawn target",
                HostErrorKind::Ownership,
            ));
        }
        let mut native_exited = |status| {
            receipt.observed_exit_code = status;
            HostError::new("native exited during spawn", HostErrorKind::Unknown)
        };
        let pid = initial.address.pid.ok_or_else(|| native_exited(initial.exit_code))?;
        let (device, inode) = self.socket_identity()?;
        let created_session = self.shared.as_ref().is_some_and(|shared| shared.session.is_none());
        let binding = target_binding(self.directory.receipt(), device, inode,
            self.shared.as_ref().map(|shared| shared.endpoint.as_path()), created_session);
        let set = self.command(
            vec![
                "set-option".into(),
                "-p".into(),
                "-t".into(),
                initial.address.pane.clone().into(),
                "@tac_binding".into(),
                binding.clone().into(),
            ],
            None,
            clock,
            deadline,
        )?;
        if !set.success() {
            return Err(command_error(&set, "tmux owner binding"));
        }
        let owner = super::process::process_parent_birth(pid).ok();
        let observation = SpawnObservation {
            directory: self.directory.receipt().clone(), endpoint: self.endpoint.clone(),
            socket_device: device, socket_inode: inode, shared_endpoint: self.shared.is_some(),
            created_session, session: initial.address.session.clone(), window: initial.address.window.clone(),
            pane: initial.address.pane.clone(), pane_pid: pid,
            birth_identity: owner.as_ref().map(|(_, birth)| birth.clone()),
            columns: initial.columns, rows: initial.rows, binding: binding.clone(),
            executable: plan.executable.clone(), inputs: inputs.clone(),
            provider: resolved.provider().clone(), cwd: resolved.request().paths.cwd.clone(),
            native: resolved.request().native.clone(), evidence_kind: resolved.request().evidence_kind,
            candidate_sha256,
        };
        // Persist attribution before native identity polling. A callback failure
        // stops all further effects; it never authorizes replay of the spawn.
        observe(&observation)?;
        let mut awaiting_relay = relay;
        loop {
            let pane = self.query_pane(&initial.address.pane, clock, deadline)?;
            if pane.address.session != initial.address.session
                || pane.address.window != initial.address.window
                || pane.address.pane != initial.address.pane
                || pane.address.pid.is_some_and(|reported| reported != pid)
                || pane.binding != binding
            {
                return Err(HostError::new(
                    "spawn pane changed",
                    HostErrorKind::Ownership,
                ));
            }
            if pane.dead {
                return Err(native_exited(pane.exit_code));
            }
            let budget = remaining(clock, deadline).ok_or_else(|| {
                HostError::new("native identity deadline", HostErrorKind::Deadline)
            })?;
            if awaiting_relay {
                // tmux returns the pane PID before launch.sh has necessarily
                // exec'd the supervisor. Wait on that same bound incarnation;
                // only the full image capture below can authorize a grant.
                if pane.address.pid != Some(pid)
                    || owner.is_none()
                    || super::process::process_parent_birth(pid).ok() != owner
                {
                    return Err(HostError::new(
                        "relay process incarnation",
                        HostErrorKind::Ownership,
                    ));
                }
                if super::process::process_executable_path(pid)? != candidate {
                    clock.sleep(self.limits.poll_interval.min(budget));
                    continue;
                }
                let relay_process = capture_process(pid, &candidate, candidate_sha256, budget)?;
                if owner.as_ref().is_none_or(|(parent, birth)| {
                    *parent != relay_process.parent
                        || *birth != relay_process.identity.birth_identity
                }) {
                    return Err(HostError::new(
                        "relay process incarnation",
                        HostErrorKind::Ownership,
                    ));
                }
                if remaining(clock, deadline).is_none() {
                    return Err(HostError::new(
                        "relay spawn deadline",
                        HostErrorKind::Deadline,
                    ));
                }
                // Grant only after F3 has durably attributed the actual pane and process.
                let resume = if let crate::contract::plan::ExpectedSession::Resume(session) =
                    &plan.expected_session
                {
                    Some(session.native_session.as_str())
                } else {
                    None
                };
                let mut grant = serde_json::json!({
                    "observation": observation,
                    "resume": resume,
                    "model": resolved.model(),
                    "bypass": resolved.request().bypass,
                });
                if let Some(session) = &session {
                    grant["session"] = serde_json::json!(session);
                } else {
                    let arguments = plan.arguments.iter().map(|arg| arg.to_str())
                        .collect::<Option<Vec<_>>>()
                        .ok_or_else(|| HostError::new("app-server argv", HostErrorKind::Invalid))?;
                    grant["arguments"] = serde_json::json!(arguments);
                }
                let grant = serde_json::to_vec(&grant)
                .map_err(|_| HostError::new("app-server grant", HostErrorKind::Invalid))?;
                self.directory
                    .create_file("relay-grant", &grant)
                    .map_err(|_| HostError::new("app-server grant", HostErrorKind::Ownership))?;
                awaiting_relay = false;
                continue;
            }
            let native_pid = if relay {
                std::fs::read(observation.directory.path.join("relay-native"))
                    .ok()
                    .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
                    .and_then(|r| r["pid"].as_u64())
                    .and_then(|n| u32::try_from(n).ok())
                    .unwrap_or(0)
            } else {
                pid
            };
            if let Ok(mut process) = capture_process(
                native_pid,
                &plan.executable,
                resolved.request().native.executable_sha256,
                budget,
            ) {
                if remaining(clock, deadline).is_none() {
                    return Err(HostError::new(
                        "native identity deadline",
                        HostErrorKind::Deadline,
                    ));
                }
                let matches = if relay {
                    process.parent == pid && owner.is_some()
                        && super::process::process_parent_birth(pid).ok() == owner
                        && super::process::process_cwd_matches(native_pid, &plan.cwd)
                } else {
                    owner.as_ref().is_some_and(|(parent, birth)| {
                        *parent == process.parent && *birth == process.identity.birth_identity
                    })
                };
                if !matches {
                    return Err(HostError::new("spawn process incarnation", HostErrorKind::Ownership));
                }
                verify_executable_inputs(&inputs)?;
                process.inputs = inputs;
                return Ok(observation.target(process));
            }
            clock.sleep(
                self.limits
                    .poll_interval
                    .min(remaining(clock, deadline).unwrap_or_default()),
            );
        }
    }

    /// Reconcile a journaled partial spawn, never rediscover or replay one.
    /// None is positive process absence plus an absent/receipt-owned dead pane.
    pub fn recover_spawn(
        observation: &SpawnObservation,
        executable: PathBuf,
        limits: HostLimits,
        runner: R,
        clock: &dyn Clock,
        deadline: Duration,
    ) -> Result<Option<TargetReceipt>, HostError> {
        let directory = ScopedDirectory::reopen(observation.directory.clone())?;
        let expected_binding = target_binding(&observation.directory, observation.socket_device,
            observation.socket_inode, observation.shared_endpoint.then_some(observation.endpoint.as_path()),
            observation.created_session);
        if observation.binding != expected_binding || !cwd_matches(&observation.cwd)? {
            return Err(HostError::new("spawn recovery binding", HostErrorKind::Ownership));
        }
        let missing = match std::fs::symlink_metadata(&observation.endpoint) {
            Ok(_) => false,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
            Err(error) => return Err(HostError::io("spawn recovery endpoint", error)),
        };
        let mut host = if observation.shared_endpoint {
            Self::new_shared(directory, executable, limits, runner, SharedTmux {
                endpoint: observation.endpoint.clone(),
                socket: (!missing).then_some((observation.socket_device, observation.socket_inode)),
                session_name: "recovering".into(), session: (!missing).then_some(observation.session.clone()), caller: None,
            })?
        } else { Self::new(directory, executable, limits, runner)? };
        if host.endpoint != observation.endpoint || (!missing
            && host.socket_identity()? != (observation.socket_device, observation.socket_inode)) {
            return Err(HostError::new("spawn recovery socket incarnation", HostErrorKind::Ownership));
        }
        let state = super::process::sample_spawn_birth(observation.pane_pid, observation.birth_identity.as_deref());
        if missing {
            return if state == ProcessState::Exited { Ok(None) }
                else { Err(HostError::new("spawn recovery absent socket with unresolved process", HostErrorKind::Ownership)) };
        }
        let panes = host.command(vec!["list-panes".into(), "-a".into(), "-F".into(), "#{pane_id}".into()], None, clock, deadline)?;
        if !panes.success() {
            if state == ProcessState::Exited && confirms_no_server(&panes, &host.endpoint) {
                host.confirm_server_exit(observation, clock, deadline)?;
                return Ok(None);
            }
            return Err(command_error(&panes, "spawn recovery pane inventory"));
        }
        let inventory = std::str::from_utf8(&panes.stdout)
            .map_err(|_| HostError::new("spawn recovery inventory encoding", HostErrorKind::Unknown))?;
        if inventory.lines().any(|pane| !numbered(pane, '%')) {
            return Err(HostError::new("spawn recovery inventory format", HostErrorKind::Unknown));
        }
        if !inventory.lines().any(|pane| pane == observation.pane) {
            return if state == ProcessState::Exited { Ok(None) }
                else { Err(HostError::new("spawn recovery absent pane with unresolved process", HostErrorKind::Ownership)) };
        }
        let pane = host.query_pane(&observation.pane, clock, deadline)?;
        if pane.address.pid.is_some_and(|pid| pid != observation.pane_pid)
            || pane.address.session != observation.session || pane.address.window != observation.window
            || pane.address.pane != observation.pane || pane.binding != observation.binding {
            return Err(HostError::new("spawn recovery pane incarnation", HostErrorKind::Ownership));
        }
        match state {
            ProcessState::Exited if pane.dead => {
                let close = host.command(vec!["kill-pane".into(), "-t".into(), observation.pane.clone().into()], None, clock, deadline)?;
                if !close.success() { return Err(command_error(&close, "spawn recovery dead pane cleanup")); }
                // Do not claim absence from a successful write alone.
                let socket_gone = matches!(std::fs::symlink_metadata(&observation.endpoint),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound);
                if !socket_gone {
                    if host.socket_identity()? != (observation.socket_device, observation.socket_inode) {
                        return Err(HostError::new("spawn recovery cleanup socket changed", HostErrorKind::Ownership));
                    }
                    let after = host.command(vec!["list-panes".into(), "-a".into(), "-F".into(), "#{pane_id}".into()], None, clock, deadline)?;
                    if confirms_no_server(&after, &host.endpoint) {
                        host.confirm_server_exit(observation, clock, deadline)?;
                        return Ok(None);
                    }
                    let panes = std::str::from_utf8(&after.stdout).ok();
                    if !after.success() || panes.is_none_or(|panes| panes.lines()
                        .any(|pane| !numbered(pane, '%') || pane == observation.pane)) {
                        return Err(HostError::new("spawn recovery pane absence unconfirmed", HostErrorKind::Unknown));
                    }
                }
                if super::process::sample_spawn_birth(observation.pane_pid, observation.birth_identity.as_deref()) != ProcessState::Exited {
                    return Err(HostError::new("spawn recovery cleanup not confirmed", HostErrorKind::Unknown));
                }
                Ok(None)
            }
            ProcessState::Alive if !pane.dead => {
                let relay = crate::providers::owned_relay_worker(observation.provider.as_str());
                let pid = if relay {
                    std::fs::read(observation.directory.path.join("relay-native"))
                        .ok()
                        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
                        .and_then(|r| r["pid"].as_u64())
                        .and_then(|n| u32::try_from(n).ok())
                        .ok_or_else(|| HostError::new("native receipt missing", HostErrorKind::Ownership))?
                } else {
                    observation.pane_pid
                };
                let mut process = capture_process(pid, &observation.executable,
                    observation.native.executable_sha256, remaining(clock, deadline).unwrap_or_default())?;
                if relay && process.parent != observation.pane_pid
                    || !relay
                        && Some(process.identity.birth_identity.as_str())
                            != observation.birth_identity.as_deref()
                {
                    return Err(HostError::new("spawn recovery process incarnation", HostErrorKind::Ownership));
                }
                verify_executable_inputs(&observation.inputs)?;
                process.inputs = observation.inputs.clone();
                Ok(Some(observation.target(process)))
            }
            _ => Err(HostError::new("spawn recovery process unresolved", HostErrorKind::Ownership)),
        }
    }

    /// H4's captured local binding can update the same held native interaction lane.
    /// Changing SID invalidates prior scoped protocol evidence; it does not create readiness.
    pub fn bind_session(
        &mut self,
        binding: &crate::contract::session::ResumeBinding,
        lane: &dyn InputLease,
        clock: &dyn Clock,
        deadline: Duration,
    ) -> Result<TargetReceipt, HostError> {
        let mut target = self
            .target
            .clone()
            .ok_or_else(|| HostError::new("missing native target", HostErrorKind::Unknown))?;
        if lane.directory() != &target.directory {
            return Err(HostError::new("session lane", HostErrorKind::Ownership));
        }
        self.check_bound(&target, clock, deadline, true)?;
        crate::contract::session::validate_resume(
            binding,
            &crate::contract::session::ResumeExpectation {
                provider: &target.provider,
                source: target.identity(),
                cwd: &target.cwd,
                native: &target.native,
                evidence_kind: target.evidence_kind,
                mode: crate::contract::descriptor::ResumeMode::ExactId,
            },
        )
        .map_err(|_| HostError::new("native session binding", HostErrorKind::Ownership))?;
        target.native_session = Some(binding.native_session.clone());
        self.target = Some(target.clone());
        Ok(target)
    }

    fn confirm_server_exit(&mut self, observation: &SpawnObservation, clock: &dyn Clock, deadline: Duration) -> Result<(), HostError> {
        let lane = self.directory.try_lane()?;
        let receipt = self.command(vec!["-N".into(), "list-sessions".into()], None, clock, deadline)?;
        if !confirms_no_server(&receipt, &self.endpoint)
            || super::process::sample_spawn_birth(observation.pane_pid, observation.birth_identity.as_deref()) != ProcessState::Exited {
            return Err(HostError::new("spawn recovery server absence unconfirmed", HostErrorKind::Unknown));
        }
        // Closing the last pane can stop a workspace server too. Its stale
        // socket is evidence of neither a living seat nor permission to unlink.
        if observation.shared_endpoint {
            if self.socket_identity()? != (observation.socket_device, observation.socket_inode) {
                return Err(HostError::new("spawn recovery socket changed", HostErrorKind::Ownership));
            }
            return Ok(());
        }
        let result = self.directory.remove_quiescent_socket("tmux.sock", observation.socket_device, observation.socket_inode, &lane);
        match result.error { Some(error) => Err(error), None => Ok(()) }
    }

    fn cleanup_dead_socket(
        &mut self, target: &TargetReceipt, lane: &super::files::NativeLane,
        clock: &dyn Clock, deadline: Duration,
    ) -> ActionResult {
        loop {
            if self.target.as_ref() != Some(target) || target.directory != *self.directory.receipt()
                || target.endpoint != self.endpoint || lane.directory() != &target.directory
            {
                return ActionResult::refused(HostError::new("socket cleanup target", HostErrorKind::Ownership));
            }
            if let Err(error) = self.directory.check_live() { return ActionResult::refused(error); }
            match self.socket_identity() {
                Ok(identity) if identity == (target.socket_device, target.socket_inode) => {},
                Err(error) if error.kind == HostErrorKind::Io(std::io::ErrorKind::NotFound) => return ActionResult::confirmed(),
                Ok(_) => return ActionResult::refused(HostError::new("socket cleanup replacement", HostErrorKind::Ownership)),
                Err(error) => return ActionResult::refused(error),
            }
            if sample_process(&target.process) != ProcessState::Exited {
                return ActionResult::refused(HostError::new("socket cleanup native not exited", HostErrorKind::Unknown));
            }
            // -N forbids server creation. Keep the original close budget and
            // never kill-server, reinterpret an error as absence, or retry a key.
            let receipt = match self.command(vec!["-N".into(), "list-sessions".into()], None, clock, deadline) {
                Ok(receipt) => receipt,
                Err(error) => return ActionResult::refused(error),
            };
            if confirms_no_server(&receipt, &self.endpoint) {
                return self.directory.remove_quiescent_socket("tmux.sock", target.socket_device, target.socket_inode, lane);
            }
            if receipt.end != CommandEnd::Exited || !receipt.child_reaped {
                return ActionResult::refused(command_error(&receipt, "tmux socket death unverified"));
            }
            // The last-pane server can still be winding down (including an
            // exited client with a transient error). Neither that error nor
            // successful empty output grants unlink; observe until positive
            // absence or the original deadline, without repeating kill-pane.
            let Some(left) = remaining(clock, deadline) else {
                return ActionResult::refused(HostError::new("tmux socket exit deadline", HostErrorKind::Deadline));
            };
            clock.sleep(self.limits.poll_interval.min(left));
        }
    }

    /// Close only the bound pane, then remove its exact private socket after
    /// native exit and a positive no-server witness. Preserve journals, native
    /// sessions and all unrelated resources; never kill-server or recurse.
    pub fn close_owned_pane(
        &mut self,
        target: &TargetReceipt,
        clock: &dyn Clock,
        deadline: Duration,
    ) -> CloseReceipt {
        // Retain the same lane through exit observation and inode-fenced unlink.
        let lane = self.directory.try_lane();
        let action = match &lane {
            Err(error) => ActionResult::refused(error.clone()),
            Ok(_) => match self.check_bound(target, clock, deadline, false) {
                Err(error) => ActionResult::refused(error),
                Ok(_) => match self.command(
                    vec!["kill-pane".into(), "-t".into(), target.pane.clone().into()],
                    None,
                    clock,
                    deadline,
                ) {
                    Ok(result) => action_result(result, "owned pane close"),
                    Err(error) => ActionResult::refused(error),
                },
            },
        };
        let native = observe_native_exit(
            action.outcome,
            clock,
            deadline,
            self.limits.poll_interval,
            || sample_process(&target.process),
        );
        let socket_cleanup = if action.outcome == StepOutcome::Confirmed && native == ProcessState::Exited {
            if self.shared.is_some() {
                // This host owns the pane, never the workspace server/socket.
                ActionResult::confirmed()
            } else {
                match &lane {
                    Ok(lane) => self.cleanup_dead_socket(target, lane, clock, deadline),
                    Err(error) => ActionResult::refused(error.clone()),
                }
            }
        } else { ActionResult { outcome: StepOutcome::NoEffect, error: None } };
        CloseReceipt {
            pane_close: action,
            native,
            socket_cleanup,
            socket_preserved: std::fs::symlink_metadata(&self.endpoint).is_ok(),
            shared_endpoint: self.shared.is_some(),
        }
    }
}

fn command_error(receipt: &CommandReceipt, operation: &'static str) -> HostError {
    HostError::new(
        operation,
        if receipt.end == CommandEnd::TimedOut {
            HostErrorKind::Deadline
        } else {
            HostErrorKind::Command
        },
    )
}
fn action_result(receipt: CommandReceipt, operation: &'static str) -> ActionResult {
    if receipt.success() {
        ActionResult::confirmed()
    } else if receipt.may_have_executed() {
        ActionResult::uncertain(command_error(&receipt, operation))
    } else {
        ActionResult::refused(command_error(&receipt, operation))
    }
}

// Discover syntax rather than pinning a tmux version. New tmux sanitizes paste
// bytes with vis(3) unless -S is present; old tmux has no -S and no sanitization.
// Only an affirmative, unambiguous command grammar can select either path.
fn paste_buffer_arguments(
    capability: &CommandReceipt,
    name: &str,
    pane: &str,
) -> Result<Vec<OsString>, HostError> {
    if !capability.success() {
        return Err(command_error(capability, "tmux paste capability"));
    }
    let invalid = || HostError::new("tmux paste capability syntax", HostErrorKind::Unknown);
    let syntax = std::str::from_utf8(&capability.stdout).map_err(|_| invalid())?;
    let mut commands = syntax
        .lines()
        .filter(|line| line.split_whitespace().next() == Some("paste-buffer"));
    let command = commands.next().ok_or_else(invalid)?;
    if commands.next().is_some() {
        return Err(invalid());
    }
    let flags: Vec<_> = command
        .split_whitespace()
        .filter_map(|word| word.strip_prefix("[-")?.strip_suffix(']'))
        .filter(|flags| !flags.is_empty() && flags.bytes().all(|b| b.is_ascii_alphabetic()))
        .collect();
    if !flags.iter().any(|flags| flags.contains('r')) {
        return Err(invalid());
    }
    let mut arguments: Vec<OsString> = vec!["paste-buffer".into(), "-r".into()];
    if flags.iter().any(|flags| flags.contains('S')) {
        arguments.push("-S".into());
    }
    arguments.extend(["-b".into(), name.into(), "-t".into(), pane.into()]);
    Ok(arguments)
}

impl<R: CommandRunner> PhysicalTransport for TmuxHost<R> {
    fn acquire_lane(&mut self, target: &TargetReceipt) -> Result<Box<dyn InputLease>, HostError> {
        if self.target.as_ref() != Some(target) {
            return Err(HostError::new(
                "input lane binding",
                HostErrorKind::Ownership,
            ));
        }
        Ok(Box::new(self.directory.try_lane()?))
    }
    fn validate_target(
        &mut self,
        target: &TargetReceipt,
        clock: &dyn Clock,
        deadline: Duration,
    ) -> Result<ProcessAliveEvidence, HostError> {
        self.check_bound(target, clock, deadline, true)?;
        Ok(ProcessAliveEvidence {
            process: target.process.identity.clone(),
        })
    }
    fn capture(
        &mut self,
        target: &TargetReceipt,
        clock: &dyn Clock,
        deadline: Duration,
        freshness: Duration,
    ) -> Result<HostCapture, HostError> {
        let pane = self.check_bound(target, clock, deadline, true)?;
        let result = self.command(
            vec![
                "capture-pane".into(),
                "-p".into(),
                "-t".into(),
                target.pane.clone().into(),
            ],
            None,
            clock,
            deadline,
        )?;
        if !result.success() {
            return Err(command_error(&result, "tmux capture"));
        }
        if result.stdout.len() > self.limits.max_capture_bytes {
            return Err(HostError::new("capture bounds", HostErrorKind::Invalid));
        }
        let text = String::from_utf8(result.stdout)
            .map_err(|_| HostError::new("capture encoding", HostErrorKind::Unknown))?;
        self.sequence = self
            .sequence
            .checked_add(1)
            .ok_or_else(|| HostError::new("capture sequence", HostErrorKind::Invalid))?;
        Ok(HostCapture {
            scope: target.scope(self.sequence, clock.now(), freshness, "tmux-current-pane"),
            text,
            mode: pane.mode,
        })
    }
    fn prepare_host_mode(
        &mut self,
        target: &TargetReceipt,
        clock: &dyn Clock,
        deadline: Duration,
    ) -> HostPreparation {
        let before = match self.check_bound(target, clock, deadline, true) {
            Ok(pane) => pane.mode,
            Err(error) => {
                return HostPreparation {
                    mode_before: PaneMode::Unknown("unobserved".into()),
                    control_commands_confirmed: 0,
                    control_commands_uncertain: 0,
                    error: Some(error),
                }
            }
        };
        let mut report = HostPreparation {
            mode_before: before.clone(),
            control_commands_confirmed: 0,
            control_commands_uncertain: 0,
            error: None,
        };
        match before {
            PaneMode::Normal => {}
            PaneMode::Copy | PaneMode::View => {
                let action = match self.command(
                    vec![
                        "send-keys".into(),
                        "-X".into(),
                        "-t".into(),
                        target.pane.clone().into(),
                        "cancel".into(),
                    ],
                    None,
                    clock,
                    deadline,
                ) {
                    Ok(result) => action_result(result, "host copy-mode cancel"),
                    Err(error) => ActionResult::refused(error),
                };
                if action.outcome == StepOutcome::Confirmed {
                    report.control_commands_confirmed = 1;
                }
                if action.outcome == StepOutcome::MayHaveOccurred {
                    report.control_commands_uncertain = 1;
                }
                report.error = action.error;
                if report.error.is_none() {
                    match self.check_bound(target, clock, deadline, true) {
                        Ok(pane) if pane.mode == PaneMode::Normal => {}
                        _ => {
                            report.error = Some(HostError::new(
                                "host mode did not clear",
                                HostErrorKind::Unknown,
                            ))
                        }
                    }
                }
            }
            PaneMode::Unknown(_) => {
                report.error = Some(HostError::new("unknown host mode", HostErrorKind::Unknown))
            }
        }
        report
    }
    fn stage_buffer(
        &mut self,
        target: &TargetReceipt,
        name: &str,
        bytes: &[u8],
        mode: PasteMode,
        clock: &dyn Clock,
        deadline: Duration,
    ) -> ActionResult {
        if bytes.len() > self.limits.max_payload_bytes
            || !name.starts_with("tac-")
            || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return ActionResult::refused(HostError::new(
                "owned buffer request",
                HostErrorKind::Invalid,
            ));
        }
        if let Err(error) = self.check_bound(target, clock, deadline, true) {
            return ActionResult::refused(error);
        }
        let listed = match self.command(
            vec!["list-buffers".into(), "-F".into(), "#{buffer_name}".into()],
            None,
            clock,
            deadline,
        ) {
            Ok(result) if result.success() => result,
            Ok(result) => {
                return ActionResult::refused(command_error(&result, "buffer name query"))
            }
            Err(error) => return ActionResult::refused(error),
        };
        let Ok(names) = std::str::from_utf8(&listed.stdout) else {
            return ActionResult::refused(HostError::new(
                "buffer name query",
                HostErrorKind::Unknown,
            ));
        };
        if names.lines().any(|existing| existing == name) || self.buffers.contains_key(name) {
            return ActionResult::refused(HostError::new(
                "existing buffer is not overwritten",
                HostErrorKind::Conflict,
            ));
        }
        // Reserve before the command: failures may still have created this exact buffer.
        self.buffers.insert(name.to_string(), mode);
        // tmux -p only frames when MODE_BRACKETPASTE is set; it is not an unconditional
        // framing guarantee. Put the complete paired frame in this single owned paste.
        // No isolated CSI201~ is ever sent as a recovery key or separate operation.
        let wire = if mode == PasteMode::Bracketed {
            [b"\x1b[200~".as_slice(), bytes, b"\x1b[201~".as_slice()].concat()
        } else {
            bytes.to_vec()
        };
        match self.command(
            vec!["load-buffer".into(), "-b".into(), name.into(), "-".into()],
            Some(wire),
            clock,
            deadline,
        ) {
            Ok(result) => action_result(result, "stage owned buffer"),
            Err(error) => ActionResult::refused(error),
        }
    }
    fn paste_buffer(
        &mut self,
        target: &TargetReceipt,
        name: &str,
        mode: PasteMode,
        clock: &dyn Clock,
        deadline: Duration,
    ) -> ActionResult {
        if self.buffers.get(name) != Some(&mode) {
            return ActionResult::refused(HostError::new(
                "unknown buffer owner/mode",
                HostErrorKind::Ownership,
            ));
        }
        if let Err(error) = self.check_bound(target, clock, deadline, true) {
            return ActionResult::refused(error);
        }
        let args = if mode == PasteMode::DirectTyping {
            // Read only this attempt's staged buffer. Literal typing contains no
            // terminal control bytes and does NOT include the submit key.
            let result = match self.command(
                vec!["save-buffer".into(), "-b".into(), name.into(), "-".into()],
                None,
                clock,
                deadline,
            ) {
                Ok(result) if result.success() => result,
                Ok(result) => {
                    return ActionResult::refused(command_error(
                        &result,
                        "read owned control buffer",
                    ))
                }
                Err(error) => return ActionResult::refused(error),
            };
            let text = match std::str::from_utf8(&result.stdout) {
                Ok(text)
                    if !text.is_empty()
                        && text.len() <= self.limits.max_payload_bytes
                        && text.bytes().all(|byte| (b' '..=b'~').contains(&byte)) =>
                {
                    text
                }
                _ => {
                    return ActionResult::refused(HostError::new(
                        "literal control bytes",
                        HostErrorKind::Invalid,
                    ))
                }
            };
            if let Err(error) = self.check_bound(target, clock, deadline, true) {
                return ActionResult::refused(error);
            }
            vec![
                "send-keys".into(),
                "-l".into(),
                "-t".into(),
                target.pane.clone().into(),
                "--".into(),
                text.into(),
            ]
        } else {
            // Query all syntax for compatibility with tmux versions whose
            // list-commands does not accept a single command argument. This is
            // read-only and shares the action deadline; errors never cause a
            // trial paste or a second paste without -S.
            let capability =
                match self.command(vec!["list-commands".into()], None, clock, deadline) {
                    Ok(receipt) => receipt,
                    Err(error) => return ActionResult::refused(error),
                };
            let arguments = match paste_buffer_arguments(&capability, name, &target.pane) {
                Ok(arguments) => arguments,
                Err(error) => return ActionResult::refused(error),
            };
            if let Err(error) = self.check_bound(target, clock, deadline, true) {
                return ActionResult::refused(error);
            }
            arguments
        };
        match self.command(args, None, clock, deadline) {
            Ok(result) => action_result(result, "insert owned input"),
            Err(error) => ActionResult::refused(error),
        }
    }
    fn release_buffer(
        &mut self,
        target: &TargetReceipt,
        name: &str,
        clock: &dyn Clock,
        deadline: Duration,
    ) -> ActionResult {
        if !self.buffers.contains_key(name) {
            return ActionResult::refused(HostError::new(
                "unknown buffer owner",
                HostErrorKind::Ownership,
            ));
        }
        if let Err(error) = self.check_bound(target, clock, deadline, false) {
            return ActionResult::refused(error);
        }
        let action = match self.command(
            vec!["delete-buffer".into(), "-b".into(), name.into()],
            None,
            clock,
            deadline,
        ) {
            Ok(result) => action_result(result, "release owned buffer"),
            Err(error) => ActionResult::refused(error),
        };
        if action.outcome == StepOutcome::Confirmed {
            self.buffers.remove(name);
        }
        action
    }
    fn key(
        &mut self,
        target: &TargetReceipt,
        key: PhysicalKey,
        clock: &dyn Clock,
        deadline: Duration,
    ) -> ActionResult {
        if let Err(error) = self.check_bound(target, clock, deadline, true) {
            return ActionResult::refused(error);
        }
        let literal = match key {
            PhysicalKey::Enter => "Enter",
            PhysicalKey::LineFeed | PhysicalKey::CtrlJ => "C-j",
            PhysicalKey::Up => "Up",
            PhysicalKey::Down => "Down",
            PhysicalKey::Tab => "Tab",
            PhysicalKey::Escape => "Escape",
            PhysicalKey::ConfirmYes => "y",
        };
        match self.command(
            vec![
                "send-keys".into(),
                "-t".into(),
                target.pane.clone().into(),
                literal.into(),
            ],
            None,
            clock,
            deadline,
        ) {
            Ok(result) => action_result(result, "native key"),
            Err(error) => ActionResult::refused(error),
        }
    }
}

#[cfg(test)]
mod bound_process_tests {
    use super::*;

    #[derive(Default)]
    struct TestClock(std::cell::Cell<Duration>);
    impl Clock for TestClock {
        fn now(&self) -> Duration {
            self.0.get()
        }
        fn sleep(&self, duration: Duration) {
            self.0.set(self.0.get() + duration);
        }
    }

    fn syntax_receipt(stdout: &[u8]) -> CommandReceipt {
        CommandReceipt {
            end: CommandEnd::Exited,
            exit_code: Some(0),
            child_pid: Some(12345),
            child_reaped: true,
            stdout: stdout.to_vec(),
            stderr: vec![],
            elapsed: Duration::ZERO,
        }
    }

    #[test]
    fn only_exact_reaped_endpoint_bound_no_server_diagnostic_authorizes_cleanup() {
        let endpoint = std::path::Path::new("/owned/private/tmux.sock");
        let dead = || {
            let mut receipt = syntax_receipt(b"");
            receipt.exit_code = Some(1);
            receipt.stderr = b"no server running on /owned/private/tmux.sock\n".to_vec();
            receipt
        };
        assert!(confirms_no_server(&dead(), endpoint));
        for case in 0..8 {
            let mut bad = dead();
            match case {
                0 => bad.exit_code = Some(0),
                1 => bad.exit_code = Some(2),
                2 => bad.child_reaped = false,
                3 => bad.stdout = b"$0\n".to_vec(),
                4 => bad.stderr = b"no server running on /another/tmux.sock\n".to_vec(),
                5 => bad.stderr = b"no sessions\n".to_vec(),
                6 => bad.stderr = b"error connecting to /owned/private/tmux.sock (Permission denied)\n".to_vec(),
                _ => bad.stderr.extend_from_slice(b"additional error\n"),
            }
            assert!(!confirms_no_server(&bad, endpoint), "case {case}");
        }
        // A successful query with no sessions still does not prove a dead server.
        assert!(!confirms_no_server(&syntax_receipt(b""), endpoint));
        for end in [CommandEnd::NotStarted, CommandEnd::TimedOut, CommandEnd::OutputLimit,
            CommandEnd::OutputRejected, CommandEnd::IoError, CommandEnd::Unsupported]
        {
            let mut bad = dead(); bad.end = end;
            assert!(!confirms_no_server(&bad, endpoint));
        }
    }

    #[test]
    fn complete_empty_query_frame_means_absent_not_successful_spawn() {
        for blank in [vec![""; 13].join("\t"), vec![" "; 13].join("\t"), vec![""; 13].join(r"\t")] {
            let frame = format!("{blank}\n");
            let error = parse_pane(frame.as_bytes(), PaneMetadataStage::Query).unwrap_err();
            assert_eq!(error.kind, HostErrorKind::PaneAbsent);
            assert_eq!(error.metadata.unwrap().actual_fields, 13);
            assert_eq!(parse_pane(frame.as_bytes(), PaneMetadataStage::NewSession).unwrap_err().kind, HostErrorKind::Unknown);
        }
        for frame in [String::new(), "\n".into(), "\t".repeat(11), format!("{}\n\n", "\t".repeat(12)), format!("$1{}\n", "\t".repeat(12))] {
            assert_ne!(parse_pane(frame.as_bytes(), PaneMetadataStage::Query).unwrap_err().kind, HostErrorKind::PaneAbsent);
        }
    }

    #[test]
    #[cfg(unix)]
    fn shared_host_supports_long_durable_resource_root() {
        use crate::contract::types::{InstanceIdentity, ScopeId, SeatId, InstanceId, Generation};
        use std::os::unix::fs::DirBuilderExt;
        struct NoCommands;
        impl CommandRunner for NoCommands {
            fn run(&mut self, _: &CommandRequest) -> CommandReceipt { panic!("construction must not run tmux") }
        }
        let root = std::path::Path::new("/tmp").canonicalize().unwrap().join(format!("tac-root-{}-{}",
            std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        std::fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        let durable = root.join("桌面-".repeat(20));
        std::fs::create_dir(&durable).unwrap();
        let directory = ScopedDirectory::create(&durable.join("native"), InstanceIdentity {
            scope: ScopeId::new("scope").unwrap(), seat: SeatId::new("seat").unwrap(),
            instance: InstanceId::new("instance").unwrap(), generation: Generation(1),
        }).unwrap();
        let receipt = directory.receipt().clone();
        let limits = HostLimits { command_output: OutputLimits { stdout: 4096, stderr: 4096, stdin: 4096 },
            max_script_bytes: 4096, max_capture_bytes: 4096, max_payload_bytes: 4096,
            max_executable_bytes: 4096, poll_interval: Duration::from_millis(10), columns: 80, rows: 24 };
        let tmux = PathBuf::from("/fixture/tmux");
        assert!(directory.path().join("tmux.sock").as_os_str().as_encoded_bytes().len() >= 104);
        assert!(TmuxHost::new(directory, tmux.clone(), limits, NoCommands).is_err());
        let shared = SharedTmux { endpoint: root.join("shared.sock"), socket: None,
            session_name: "team".into(), session: None, caller: None };
        let mut too_long = shared.clone();
        too_long.endpoint = durable.join("shared.sock");
        assert!(TmuxHost::new_shared(ScopedDirectory::reopen(receipt.clone()).unwrap(), tmux.clone(),
            limits, NoCommands, too_long).is_err());
        let host = TmuxHost::new_shared(ScopedDirectory::reopen(receipt).unwrap(), tmux,
            limits, NoCommands, shared.clone()).unwrap();
        assert_eq!(host.endpoint, shared.endpoint);
        assert!(!host.endpoint.exists());
        assert!(!host.directory.path().join("tmux.sock").exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn stale_shared_socket_requires_a_bounded_no_autostart_absence_witness() {
        struct Runner(Option<CommandReceipt>);
        impl CommandRunner for Runner {
            fn run(&mut self, request: &CommandRequest) -> CommandReceipt {
                assert_eq!(request.arguments[3..], [OsString::from("-N"), "list-sessions".into()]);
                assert_eq!(request.budget, Duration::from_secs(2));
                assert!(request.stdin.is_none());
                self.0.take().expect("only one read-only probe")
            }
        }
        let endpoint = std::path::Path::new("/tmp").join(format!("tac-dead-{}-{}.sock", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        let tmux = std::path::Path::new("/fixture/tmux");
        let limits = OutputLimits { stdout: 4096, stderr: 4096, stdin: 1 };
        assert!(shared_server_absent(tmux, &endpoint, &mut Runner(None), Duration::from_secs(2), limits).unwrap());
        drop(std::os::unix::net::UnixListener::bind(&endpoint).unwrap());
        for case in 0..5 {
            let mut receipt = syntax_receipt(b"");
            receipt.exit_code = Some(1);
            receipt.stderr = format!("no server running on {}\n", endpoint.display()).into_bytes();
            match case {
                1 => { receipt.exit_code = Some(0); receipt.stderr.clear(); },
                2 => receipt.end = CommandEnd::TimedOut,
                3 => receipt.stderr = b"permission denied\n".to_vec(),
                4 => receipt.child_reaped = false,
                _ => {},
            }
            let result = shared_server_absent(tmux, &endpoint, &mut Runner(Some(receipt)), Duration::from_secs(2), limits);
            match case {
                0 => assert!(result.unwrap()),
                1 => assert!(!result.unwrap()),
                _ => assert!(result.is_err(), "unknown observation {case} must not prove absence"),
            }
        }
        assert!(endpoint.exists(), "observations must not unlink the shared socket");
        std::fs::remove_file(endpoint).unwrap();
    }

    #[test]
    fn paste_syntax_selects_unsanitized_bytes_without_breaking_legacy_tmux() {
        for (syntax, unsanitized) in [
            ("paste-buffer (pasteb) [-dprS] [-b buffer-name] [-s separator] [-t target-pane]\n", true),
            ("paste-buffer [-dprS] [-b buffer-name] [-t target-pane]\n", true),
            ("paste-buffer (pasteb) [-dpr] [-b buffer-name] [-t target-pane]\n", false),
            // -S on an unrelated command is not a paste capability.
            ("display-message [-S]\npaste-buffer (pasteb) [-dpr] [-b buffer-name]\n", false),
        ] {
            let arguments =
                paste_buffer_arguments(&syntax_receipt(syntax.as_bytes()), "tac-owned", "%7")
                    .unwrap();
            let mut expected: Vec<OsString> = vec!["paste-buffer".into(), "-r".into()];
            if unsanitized {
                expected.push("-S".into());
            }
            expected.extend(["-b".into(), "tac-owned".into(), "-t".into(), "%7".into()]);
            assert_eq!(arguments, expected);
        }
    }

    #[test]
    fn missing_malformed_or_ambiguous_paste_syntax_never_selects_legacy_fallback() {
        for syntax in [
            "",
            "not-paste-buffer [-dprS]\n",
            "paste-buffer\n",
            "paste-buffer [-dpS] [-b buffer-name]\n",
            "paste-buffer [-dprS\n",
            "paste-buffer [-dpr]\npaste-buffer [-dprS]\n",
        ] {
            assert!(
                paste_buffer_arguments(&syntax_receipt(syntax.as_bytes()), "tac-owned", "%7")
                    .is_err(),
                "{syntax:?}"
            );
        }
        assert!(paste_buffer_arguments(
            &syntax_receipt(b"paste-buffer [-dpr]\xff"), "tac-owned", "%7"
        ).is_err());
    }

    #[test]
    fn failed_or_incomplete_capability_receipts_cannot_authorize_a_paste() {
        for end in [
            CommandEnd::NotStarted,
            CommandEnd::TimedOut,
            CommandEnd::OutputLimit,
            CommandEnd::OutputRejected,
            CommandEnd::IoError,
            CommandEnd::Unsupported,
        ] {
            let mut receipt = syntax_receipt(b"paste-buffer [-dprS]\n");
            receipt.end = end;
            assert!(paste_buffer_arguments(&receipt, "tac-owned", "%7").is_err());
        }
        for exit_code in [None, Some(1)] {
            let mut receipt = syntax_receipt(b"paste-buffer [-dprS]\n");
            receipt.exit_code = exit_code;
            assert!(paste_buffer_arguments(&receipt, "tac-owned", "%7").is_err());
        }
    }

    #[test]
    fn close_observation_waits_through_transient_states_for_actual_exit() {
        let clock = TestClock::default();
        let mut sequence = [
            ProcessState::Alive,
            ProcessState::Replaced,
            ProcessState::Unknown(HostError::new("process birth", HostErrorKind::Unknown)),
            ProcessState::Exited,
        ]
        .into_iter();
        let result = observe_native_exit(
            StepOutcome::Confirmed,
            &clock,
            Duration::from_secs(30),
            Duration::from_millis(100),
            || sequence.next().expect("no sample after Exited"),
        );
        assert_eq!(result, ProcessState::Exited);
        assert_eq!(clock.now(), Duration::from_millis(300));
        assert!(sequence.next().is_none());
    }

    #[test]
    fn close_observation_is_bounded_and_never_turns_nonexit_into_success() {
        for state in [
            ProcessState::Alive,
            ProcessState::Replaced,
            ProcessState::Unknown(HostError::new("process birth", HostErrorKind::Unknown)),
        ] {
            let clock = TestClock::default();
            let mut samples = 0;
            let result = observe_native_exit(
                StepOutcome::Confirmed,
                &clock,
                Duration::from_millis(250),
                Duration::from_millis(100),
                || {
                    samples += 1;
                    state.clone()
                },
            );
            assert_eq!(result, state);
            assert_eq!(clock.now(), Duration::from_millis(250));
            assert_eq!(samples, 4);
        }
    }

    #[test]
    fn refused_close_and_already_exited_do_not_start_a_wait_loop() {
        for (outcome, state) in [
            (StepOutcome::NoEffect, ProcessState::Alive),
            (StepOutcome::Confirmed, ProcessState::Exited),
        ] {
            let clock = TestClock::default();
            let mut samples = 0;
            let result = observe_native_exit(
                outcome,
                &clock,
                Duration::from_secs(30),
                Duration::from_millis(100),
                || {
                    samples += 1;
                    state.clone()
                },
            );
            assert_eq!(result, state);
            assert_eq!(clock.now(), Duration::ZERO);
            assert_eq!(samples, 1);
        }
    }

    #[test]
    fn process_gate_preserves_each_state_and_probe_error_without_weakening_checks() {
        for require_alive in [false, true] {
            for state in [
                ProcessState::Alive,
                ProcessState::Exited,
                ProcessState::Replaced,
                ProcessState::Unknown(HostError::new(
                    "process birth",
                    HostErrorKind::Io(std::io::ErrorKind::PermissionDenied),
                )),
            ] {
                let mut samples = 0;
                let result = check_bound_process(44123, Some(44123), false, require_alive, || {
                    samples += 1;
                    state.clone()
                });
                assert_eq!(samples, 1);
                if state == ProcessState::Alive {
                    assert!(result.is_ok());
                } else {
                    let error = result.unwrap_err();
                    let diagnostic = error.process.as_ref().unwrap();
                    assert_eq!(diagnostic.expected_pid, 44123);
                    assert_eq!(diagnostic.sampled.as_ref(), Some(&state));
                    assert_eq!(diagnostic.require_alive, require_alive);
                    let shown = error.to_string();
                    assert!(shown.contains("stage=check-bound; expected_pid=44123"));
                    assert!(shown.contains(&format!("process_state=Some({state:?})")));
                }
            }
        }
    }

    #[test]
    fn dead_pane_keeps_the_existing_shutdown_and_live_action_short_circuit() {
        for require_alive in [false, true] {
            let result = check_bound_process(44123, Some(44123), true, require_alive, || {
                panic!("a dead pane must not sample a possibly recycled PID")
            });
            if require_alive {
                let error = result.unwrap_err();
                assert_eq!(error.process.as_ref().unwrap().sampled, None);
                assert!(error.to_string().contains("pane_dead=true; require_alive=true"));
            } else {
                assert!(result.is_ok());
            }
        }
    }
}
