#![allow(dead_code)]

//! ---
//! purpose: shared hermetic integration fixture and exact resource ledger
//! contract:
//!   provides:
//!     - caller-environment scrubbing and fixture-owned process/socket cleanup
//!   depends:
//!     - std process/filesystem primitives
//!   boundary:
//!     - teardown touches only registered PIDs and tmux sockets
//! maturity: wired
//! ---

#[path = "proc_guard.rs"]
pub mod proc_guard;

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use serde_json::Value;

pub const CALLER_IDENTITY_ENVS: &[&str] = &[
    "TMUX",
    "TMUX_PANE",
    "TEAM_AGENT_LEADER_PANE_ID",
    "TEAM_AGENT_LEADER_SESSION_UUID",
    "TEAM_AGENT_LEADER_SESSION_UUID_OVERRIDE",
    "TEAM_AGENT_LEADER_SESSION_NAME",
    "TEAM_AGENT_LEADER_PROVIDER",
    "TEAM_AGENT_CALLER_PROVIDER",
    "TEAM_AGENT_CALLER_PANE_ID",
    "TEAM_AGENT_CALLER_TMUX_ENDPOINT",
    "TEAM_AGENT_MACHINE_FINGERPRINT",
    "TEAM_AGENT_WORKSPACE",
    "TEAM_AGENT_TEAM_ID",
    "TEAM_AGENT_OWNER_TEAM_ID",
    "TEAM_AGENT_ACTIVE_TEAM",
    "TEAM_AGENT_ID",
    "TEAM_AGENT_AGENT_ID",
    "TEAM_AGENT_AUTH_MODE",
    "TEAM_AGENT_LEADER_BYPASS",
    "TEAM_AGENT_LEADER_BYPASS_SOURCE",
    "TEAM_AGENT_LEADER_BYPASS_PROVIDER",
    "TEAM_AGENT_LEADER_BYPASS_FLAG",
    "TEAM_AGENT_MCP_AUTO_APPROVE",
    "TEAM_AGENT_MCP_AUTO_APPROVE_SOURCE",
];

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn test_binary_path() -> PathBuf {
    let path = if let Ok(path) = std::env::var("CARGO_BIN_EXE_team-agent") {
        PathBuf::from(path)
    } else {
        std::env::current_exe()
            .expect("test executable path")
            .parent()
            .and_then(|deps| deps.parent())
            .map(|target| target.join("team-agent"))
            .expect("team-agent test binary path")
    };
    assert!(
        path.is_file(),
        "team-agent test binary does not exist: {}; run `cargo build -p team-agent --bin team-agent` first",
        path.display()
    );
    path
}

/// Team tool servers run every tool call as the `team-agent` found on PATH.
/// Put the build under test first so no machine-wide install answers for it.
pub fn path_with_test_binary(path: Option<std::ffi::OsString>) -> std::ffi::OsString {
    let dir = test_binary_path()
        .parent()
        .expect("test binary directory")
        .to_path_buf();
    std::env::join_paths(
        std::iter::once(dir).chain(std::env::split_paths(&path.unwrap_or_default())),
    )
    .expect("PATH with the test binary")
}

/// A fixture launching a real provider shell doesn't need the Actions job's
/// command files or runner metadata. Preserve PATH and the rest of its toolchain.
pub fn remove_actions_job_env(command: &mut Command) {
    for (key, _) in std::env::vars_os() {
        if key.to_str().is_some_and(|key| {
            ["GITHUB_", "ACTIONS_", "RUNNER_"].iter().any(|prefix| key.starts_with(prefix))
        }) {
            command.env_remove(key);
        }
    }
}

/// The CI-selected public tmux tool, retained before a test isolates PATH.
/// This is a fixture driver path, not production executable authorization.
pub fn fixture_tmux_binary() -> PathBuf {
    let path = std::env::var_os("CONTRACT_TMUX").map(PathBuf::from).unwrap_or_else(|| {
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .map(|directory| directory.join("tmux")).find(|path| path.is_file())
            .expect("tmux fixture driver is required")
    });
    path.canonicalize().expect("canonical tmux fixture driver")
}

/// 0.5.43 debt-sweep (debt-sweep-locate.md §4.2): short, process-unique
/// absolute tmux socket path for tests that exec real `tmux -S`. Root
/// cause of the Gate2 flake is macOS `AF_UNIX sun_path` >104 bytes when
/// tests inherit `/var/folders/...` from `temp_dir()`; this helper
/// keeps the returned path deterministically < 100 bytes so
/// `sun_path` (incl. NUL) stays safe with headroom.
///
/// Basename shape: `ta43-<short-tag>-<pid>-<counter>-<hash>.sock` under
/// `/private/tmp` (macOS/BSD-friendly short root). Never falls back to
/// the default tmux socket. Long tags are truncated + hashed to
/// preserve traceability while capping length. Panics if the resulting
/// path is still >=100 bytes (fail-closed vs. fail-open silent long
/// path).
pub fn short_tmux_socket(tag: &str) -> PathBuf {
    // Short root: macOS uses /private/tmp (12 chars); other Unix
    // (incl. Linux CI) uses /tmp (4 chars). Both leave ~90+ bytes
    // for basename — plenty for tag+pid+counter+hash. Root is
    // intentionally NOT the hermetic HOME workspace because sockets
    // must survive across `HermeticTestEnv` Drops when the test needs
    // to hand-off. Sockets are cleaned by the owning fixture's Drop
    // (see `TestWorkspace::cleanup_owned_tmux` / `TmuxServer::drop`).
    // Mirrors te's `short_test_base` in `support/debt_sweep_0543.rs`
    // (4b13e9f portable-fixtures patch): macOS→/private/tmp,
    // other Unix→/tmp, non-Unix→temp_dir.
    let root = if cfg!(target_os = "macos") {
        PathBuf::from("/private/tmp")
    } else if cfg!(unix) {
        PathBuf::from("/tmp")
    } else {
        std::env::temp_dir()
    };
    // Truncate the tag to 24 bytes; append 4-hex-char hash of the
    // original tag so distinct long tags remain distinct.
    let short_tag: String = tag.chars().take(24).collect();
    let hash = short_hash4(tag);
    let pid = std::process::id();
    let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
    let basename = format!("ta43-{short_tag}-{pid}-{counter}-{hash}.sock");
    let path = root.join(&basename);
    let byte_len = path.as_os_str().to_string_lossy().len();
    assert!(
        byte_len < 100,
        "short_tmux_socket produced {}-byte path (target <100, sun_path cap 104): {}",
        byte_len,
        path.display()
    );
    path
}

fn short_hash4(input: &str) -> String {
    // Cheap deterministic 4-hex-char hash (FNV-1a 32-bit truncated).
    // Not cryptographic; only for uniqueness spread across long tags.
    let mut hash: u32 = 0x811c9dc5;
    for byte in input.as_bytes() {
        hash ^= u32::from(*byte);
        hash = hash.wrapping_mul(0x01000193);
    }
    format!("{:04x}", hash & 0xffff)
}

/// A quiescent coordinator stand-in with real argv/cwd ownership evidence.
/// It does not boot a daemon or overwrite the compatibility metadata under test.
#[cfg(unix)]
pub fn spawn_owned_coordinator(workspace: &Path) -> proc_guard::FixtureGroup {
    let mut command = Command::new("/bin/bash");
    command.args(["-c", "exec -a \"$0\" /bin/bash -c 'read -r -t 30 _; exit 0' \"$0\" \"$@\""])
        .arg(workspace.join("team-agent"))
        .arg("coordinator")
        .arg("--workspace")
        .arg(workspace)
        .current_dir(workspace)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    proc_guard::FixtureGroup::spawn(&mut command, workspace, std::time::Duration::from_secs(30))
}

/// Simulate an already-running coordinator for IN-PROCESS SUT calls only.
/// The matching metadata uses the test PID; never use this for a spawned CLI.
pub fn seed_in_process_coordinator(workspace: &Path) {
    let scope = team_agent::coordinator::WorkspacePath::new(workspace.to_path_buf());
    std::fs::create_dir_all(team_agent::model::paths::runtime_dir(workspace)).unwrap();
    // M4: no SQLite message store is created any more (MessageStore::open is retired).
    let pid = team_agent::coordinator::Pid::new(std::process::id());
    team_agent::coordinator::write_coordinator_metadata(
        &scope, pid, team_agent::coordinator::MetadataSource::Boot,
    ).unwrap();
    std::fs::write(team_agent::coordinator::coordinator_pid_path(&scope), pid.to_string()).unwrap();
}

/// Explicit historical/negative fixture after lawful positive startup. This
/// does not claim public start can bypass caller admission. Preserve all worker
/// topology while clearing only the active team's attachment under state-save.
pub fn seed_unattached_leader(workspace: &Path, home: &Path) {
    let runtime = team_agent::model::paths::runtime_dir(workspace);
    let lock = std::fs::OpenOptions::new().read(true).write(true)
        .open(runtime.join("state-save.lock")).expect("existing fixture state-save lock");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while !team_agent::platform::file_lock::try_lock_once_nonblocking(&lock).expect("fixture state lock") {
        assert!(std::time::Instant::now() < deadline, "fixture state lock deadline");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let path = runtime.join("state.json");
    let before: Value = serde_json::from_slice(&std::fs::read(&path).expect("fixture state")).expect("fixture JSON");
    let team = before["active_team_key"].as_str().expect("active fixture team").to_owned();
    let mut state = before.clone();
    let root = state.as_object_mut().expect("root state");
    root.remove("leader_receiver");
    root.remove("team_owner");
    let canonical = state["teams"][&team].as_object_mut().expect("canonical fixture team");
    canonical.remove("leader_receiver");
    canonical.remove("team_owner");
    assert_eq!(state["agents"], before["agents"]);
    assert_eq!(state["teams"][&team]["agents"], before["teams"][&team]["agents"]);
    assert_eq!(state["session_name"], before["session_name"]);
    assert_eq!(state["tmux_socket"], before["tmux_socket"]);
    std::fs::write(&path, serde_json::to_vec_pretty(&state).expect("encode fixture"))
        .expect("write explicit unbound fixture");
    team_agent::platform::file_lock::unlock(&lock).expect("unlock fixture state");
    // A former healthy registry projection is a separate attachment fact. Do
    // not leave it behind in a control that specifically models no attachment.
    let registry_path = home.join(".team-agent/leaders").join(format!("{}__{team}.json",
        team_agent::leader::registry::workspace_hash(workspace)));
    if registry_path.exists() {
        let entry: team_agent::leader::registry::LeaderRegistryEntry = serde_json::from_slice(
            &std::fs::read(&registry_path).expect("own fixture registry entry"))
            .expect("fixture registry JSON");
        assert_eq!(entry.workspace, std::fs::canonicalize(workspace).expect("fixture workspace"));
        assert_eq!(entry.team_key, team);
        std::fs::remove_file(registry_path).expect("remove exact own attachment projection");
    }
}

pub struct HermeticTestEnv {
    root: PathBuf,
    home: PathBuf,
    previous: Vec<(&'static str, Option<String>)>,
    fixture_caller: Vec<(&'static str, String)>,
    caller_tmux: Option<PathBuf>,
    tmux_root: proc_guard::TmuxRoot,
    /// 0.5.43 debt-sweep (§6.1): test-owned resource ledger. Drop
    /// cleanup walks these EXACT entries (never a host-wide scan).
    /// Order matters: pids first (stop coordinator/child tree), then
    /// sockets (kill exact tmux server + delete socket file), then the
    /// hermetic root (workspace removal).
    owned: Mutex<OwnedResources>,
}

#[derive(Default)]
struct OwnedResources {
    pids: Vec<u32>,
    tmux_sockets: Vec<PathBuf>,
}

#[derive(Clone, Debug)]
pub struct RegistrySnapshot {
    home: Option<PathBuf>,
    entries: Vec<(PathBuf, String)>,
}

pub struct EnvOverride {
    key: &'static str,
    previous: Option<String>,
}

// OfflineTransport models the attach/readback phases. The earlier native
// observation is a separate call; give it the same pane and the test PID.
pub fn offline_caller(hermetic: &HermeticTestEnv, pane: &str, command: &str) -> [EnvOverride; 3] {
    let tmux = hermetic.root().join("tmux");
    let fields = [
        pane,
        "parent",
        "0",
        "caller",
        "0",
        "/dev/pts/1",
        command,
        "1",
        hermetic.root().to_str().expect("fixture path"),
        "0",
        "0",
        &std::process::id().to_string(),
        "",
    ]
    .join("__TA_FIELD__");
    std::fs::write(
        &tmux,
        format!(
            "#!/bin/sh\ncase \" $* \" in *' list-panes '*) echo '{fields}';; *) exit 1;; esac\n"
        ),
    )
    .expect("offline caller fixture");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmux, std::fs::Permissions::from_mode(0o700))
            .expect("offline caller fixture");
        let observed = std::process::Command::new(&tmux)
            .arg("list-panes")
            .output()
            .expect("offline caller fixture");
        assert!(observed.status.success());
        assert_eq!(
            String::from_utf8(observed.stdout)
                .expect("offline caller fixture")
                .trim(),
            fields
        );
    }
    let path = std::env::var_os("PATH").expect("offline caller fixture");
    let path = std::env::join_paths(
        std::iter::once(hermetic.root().to_path_buf()).chain(std::env::split_paths(&path)),
    )
    .expect("offline caller fixture");
    [
        hermetic.with_env("PATH", path.to_str().expect("offline caller fixture")),
        hermetic.with_env("TMUX", "/tmp/tmux.sock,1,0"),
        hermetic.with_env("TMUX_PANE", pane),
    ]
}

impl HermeticTestEnv {
    fn isolated(tag: &str) -> Self {
        let base = std::env::var_os("TEAM_AGENT_TEST_TMP")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        std::fs::create_dir_all(&base).expect("create hermetic test tmp root");
        let root = base.join(format!(
            "ta-hermetic-{tag}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("create hermetic root");
        let root = std::fs::canonicalize(root).expect("canonicalize hermetic root");
        let home = root.join("home");
        std::fs::create_dir_all(home.join(".team-agent/leaders"))
            .expect("create hermetic registry root");

        Self {
            root,
            home,
            previous: Vec::new(),
            fixture_caller: Vec::new(),
            caller_tmux: None,
            tmux_root: proc_guard::TmuxRoot::new(),
            owned: Mutex::new(OwnedResources::default()),
        }
    }

    pub fn enter(tag: &str) -> Self {
        let mut env = Self::isolated(tag);
        for key in ["HOME", "TMUX_TMPDIR", "PATH"]
            .into_iter()
            .chain(CALLER_IDENTITY_ENVS.iter().copied())
        {
            env.previous.push((key, std::env::var(key).ok()));
        }
        unsafe {
            std::env::set_var("PATH", path_with_test_binary(std::env::var_os("PATH")));
            std::env::set_var("HOME", &env.home);
            std::env::set_var("TMUX_TMPDIR", env.tmux_root.path());
            for key in CALLER_IDENTITY_ENVS {
                std::env::remove_var(key);
            }
        }
        env
    }

    /// A terminal-positive library test must itself run under a real pane.
    /// The parent verifies a single matching case actually ran in the child.
    pub fn rerun_in_terminal() -> bool {
        if Self::test_terminal().is_some() {
            return false;
        }
        let test = std::thread::current();
        let case = test.name().expect("named libtest case");
        let env = Self::isolated("terminal");
        let socket = env.tmux_root.path().join("ta43-owned-libtest.sock");
        std::fs::write(socket.with_extension("case"), case).expect("bind case");
        let mut command = Command::new(fixture_tmux_binary());
        command
            .env_clear()
            .env("HOME", &env.home)
            .env("TMUX_TMPDIR", env.tmux_root.path())
            .env("SHELL", "/bin/sh");
        for key in [
            "PATH",
            "TMPDIR",
            "USER",
            "LANG",
            "CARGO_HOME",
            "RUSTUP_HOME",
        ] {
            if let Some(v) = std::env::var_os(key) {
                command.env(key, v);
            }
        }
        let result = command.arg("-S").arg(&socket)
            .args(["-f", "/dev/null", "new-session", "-d", "-s", "caller", "-c"])
            .arg(std::env::current_dir().expect("test cwd"))
            .args(["/bin/sh", "-c", r#""$1" --exact "$2" --include-ignored --nocapture > "$3/out" 2>&1; echo $? > "$3/status.tmp"; mv "$3/status.tmp" "$3/status""#, "run"])
            .arg(std::env::current_exe().expect("test binary"))
            .arg(case).arg(env.root()).output().expect("spawn fixture terminal");
        assert!(result.status.success(), "{result:?}");
        env.register_owned_tmux_socket(&socket);
        let until = std::time::Instant::now() + std::time::Duration::from_secs(240);
        let status = env.root().join("status");
        while !status.exists() {
            assert!(std::time::Instant::now() < until, "{case} did not finish");
            std::thread::sleep(std::time::Duration::from_millis(40));
        }
        let log = std::fs::read_to_string(env.root().join("out")).expect("libtest output");
        assert!(
            std::fs::read_to_string(status).expect("test exit").trim() == "0"
                && log.contains("test result: ok. 1 passed;"),
            "{case}: {log}"
        );
        drop(env);
        assert!(!socket.exists(), "owned fixture socket leaked after {case}");
        true
    }

    fn test_terminal() -> Option<(String, String)> {
        let tmux = std::env::var("TMUX").ok()?;
        let socket = Path::new(tmux.split(',').next()?);
        if socket.file_name()? != "ta43-owned-libtest.sock"
            || std::fs::read_to_string(socket.with_extension("case")).ok()?
                != std::thread::current().name()?
        {
            return None;
        }
        Some((tmux, std::env::var("TMUX_PANE").ok()?))
    }

    /// In-process callers must hold the existing serial(env) test lock.
    pub fn enter_with_leader(tag: &str) -> Self {
        let terminal = Self::test_terminal();
        let mut env = Self::enter(tag);
        env.assert_no_real_tmux();
        if let Some((tmux, pane)) = terminal {
            env.fixture_caller = vec![("TMUX", tmux), ("TMUX_PANE", pane)];
        } else {
            env.spawn_fixture_caller();
        }
        for (key, value) in &env.fixture_caller {
            unsafe { std::env::set_var(key, value); }
        }
        env
    }

    /// Parallel subprocess fixtures never mutate or restore the test process's
    /// HOME/caller environment. The caller is supplied only to their commands.
    pub fn for_subprocess_with_leader(tag: &str) -> Self {
        let mut env = Self::isolated(tag);
        env.spawn_fixture_caller();
        env
    }

    // Subprocess tests must run the CLI beneath the owned pane, not copy its
    // coordinates. A private local socket carries stdio and arguments in
    // memory; concurrent starts still execute concurrently under one leader.
    pub const PANE_DRIVER: &'static str = r#"
import json, os, socket, socketserver, subprocess, sys
os.umask(0o077)
class Driver(socketserver.BaseRequestHandler):
    def handle(self):
        conn = self.request
        _, fds, _, _ = socket.recv_fds(conn, 1, 3)
        try:
            cwd, argv, env = json.load(conn.makefile('rb'))
            rc = subprocess.call(sys.argv[2:] + argv, cwd=cwd, env=env, stdin=fds[0], stdout=fds[1], stderr=fds[2])
            conn.sendall(str(rc).encode())
        finally:
            for fd in fds: os.close(fd)
with socketserver.ThreadingUnixStreamServer(sys.argv[1].replace('{pane}', os.environ['TMUX_PANE']), Driver) as server:
    server.serve_forever()
"#;

    pub const PANE_CLIENT: &'static str = r#"
import json, os, socket, sys
with socket.socket(socket.AF_UNIX) as conn:
    conn.connect(sys.argv[1])
    socket.send_fds(conn, [b'!'], [0, 1, 2])
    argv = json.loads(os.environ.pop('PANE_TEST_ARGV', '[]')) + sys.argv[2:]
    cwd = os.environ.pop('PANE_TEST_CWD', os.getcwd())
    conn.sendall(json.dumps([cwd, argv, dict(os.environ)]).encode())
    conn.shutdown(socket.SHUT_WR)
    sys.exit(int(conn.makefile('rb').read()))
"#;

    /// Run a fixed CLI under this test's existing, independently managed tmux
    /// session. Only the pane child, not the relay, is the CLI under test.
    pub fn start_driver(command: &mut Command, channel: &Path, binary: &str) -> String {
        let out = command
            .args([
                "-P",
                "-F",
                "#{pane_id}",
                "python3",
                "-I",
                "-c",
                Self::PANE_DRIVER,
            ])
            .arg(channel)
            .arg(binary)
            .output()
            .expect("start terminal driver");
        assert!(out.status.success(), "{out:?}");
        let until = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while !channel.exists() {
            assert!(std::time::Instant::now() < until, "owned caller not ready");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    pub fn driver_client(channel: &Path, args: &[&str], workspace: &Path) -> Command {
        // Shutdown must inventory the real command, not a second copy in the relay.
        let mut argv = args.to_vec();
        argv.extend(["--workspace", workspace.to_str().unwrap()]);
        let mut command = Command::new("python3");
        command
            .args(["-I", "-c", Self::PANE_CLIENT])
            .arg(channel)
            .current_dir(workspace)
            .env_clear()
            .env("PANE_TEST_ARGV", serde_json::to_string(&argv).unwrap());
        command
    }

    fn spawn_fixture_caller(&mut self) {
        let socket = self.tmux_root.path().join("ta43-caller.sock");
        assert!(!socket.exists(), "fixture caller endpoint already exists");
        let tmux = fixture_tmux_binary();
        self.caller_tmux = Some(tmux.clone());
        let output = Command::new(tmux)
            .args(["-u", "-S"]).arg(&socket).args(["-f", "/dev/null", "new-session", "-d", "-s", "fixture-caller", "-c"])
            .arg(&self.root)
            .args([
                "-P",
                "-F",
                "#{pane_id}",
                "python3",
                "-I",
                "-c",
                Self::PANE_DRIVER,
            ])
            .arg(self.tmux_root.path().join("cli.sock"))
            .env("HOME", &self.home).env_remove("TMUX").env_remove("TMUX_PANE")
            .output().expect("create owned fixture caller");
        assert!(output.status.success(), "fixture caller failed: {output:?}");
        self.register_owned_tmux_socket(&socket);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while !self.tmux_root.path().join("cli.sock").exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "fixture pane driver did not start"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let pane = String::from_utf8(output.stdout).expect("fixture pane UTF8").trim().to_string();
        assert!(pane.strip_prefix('%').is_some_and(|digits| !digits.is_empty() && digits.chars().all(|ch| ch.is_ascii_digit())));
        let endpoint = socket.to_str().expect("fixture endpoint UTF8").to_string();
        // A terminal fixture only supplies native terminal coordinates.
        self.fixture_caller = vec![("TMUX", format!("{endpoint},0,0")), ("TMUX_PANE", pane)];
    }

    /// Persist the independently observed carrier of the test terminal in a
    /// worker row, as the real launch path does before handing it control.
    pub fn bind_worker(&self, row: &mut Value) {
        let endpoint = self.fixture_caller[0].1.split(',').next().unwrap();
        let pane = &self.fixture_caller[1].1;
        let out = Command::new(fixture_tmux_binary())
            .args([
                "-S",
                endpoint,
                "display-message",
                "-p",
                "-t",
                pane,
                "#{pane_pid}",
            ])
            .output()
            .expect("inspect owned caller");
        assert!(out.status.success(), "{out:?}");
        let pid = String::from_utf8(out.stdout)
            .unwrap()
            .trim()
            .parse::<u32>()
            .unwrap();
        row["native_endpoint"] = endpoint.into();
        row["pane_id"] = pane.as_str().into();
        row["pane_pid"] = pid.into();
        row["pane_birth_identity"] =
            team_agent_contract::host::process::process_birth_identity(pid)
                .expect("live worker carrier")
                .into();
        if row["provider"].is_null() {
            row["provider"] = "fake".into();
        }
    }

    pub fn worker_command(&self, binary: &str, workspace: &Path) -> Command {
        let mut command = Command::new(binary);
        self.configure_command(&mut command);
        command
            .env_clear()
            .current_dir(workspace)
            .env("HOME", workspace);
        for key in ["TMPDIR", "USER", "LANG"] {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
        command.env("PATH", path_with_test_binary(std::env::var_os("PATH")));
        for (key, value) in &self.fixture_caller {
            command.env(key, value);
        }
        command
    }

    pub fn configure_command(&self, command: &mut Command) {
        if self.caller_tmux.is_some()
            && Path::new(command.get_program())
                .file_name()
                .is_some_and(|s| s == "team-agent")
        {
            let mut client = Command::new("python3");
            client
                .args(["-I", "-c", Self::PANE_CLIENT])
                .arg(self.tmux_root.path().join("cli.sock"));
            if command.get_args().len() == 0 {
                client.arg(command.get_program());
            } else {
                let argv: Vec<_> = std::iter::once(command.get_program())
                    .chain(command.get_args())
                    .map(|arg| arg.to_str().unwrap())
                    .collect();
                client.env("PANE_TEST_ARGV", serde_json::to_string(&argv).unwrap());
            }
            if let Some(cwd) = command.get_current_dir() {
                client.current_dir(cwd);
            }
            for (key, value) in command.get_envs() {
                if let Some(value) = value {
                    client.env(key, value);
                } else {
                    client.env_remove(key);
                }
            }
            *command = client;
        }
        let path = command
            .get_envs()
            .find(|(key, _)| *key == "PATH")
            .and_then(|(_, value)| value.map(std::ffi::OsStr::to_os_string))
            .or_else(|| std::env::var_os("PATH"));
        command.env("PATH", path_with_test_binary(path));
        self.tmux_root.configure(command);
        command.env("HOME", &self.home);
        for key in CALLER_IDENTITY_ENVS {
            command.env_remove(key);
        }
        for (key, value) in &self.fixture_caller {
            command.env(key, value);
        }
    }

    pub fn workspace(&self, tag: &str) -> PathBuf {
        let path = self.root.join(format!(
            "workspace-{tag}-{}",
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&path).expect("create hermetic workspace");
        std::fs::canonicalize(path).expect("canonicalize hermetic workspace")
    }

    pub fn home(&self) -> &Path {
        &self.home
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// 0.5.43 debt-sweep (§6.1): register an exact test-owned process
    /// pid so Drop stops just that pid (never a `pgrep target/debug`
    /// scan). Multiple pids allowed for tests with coordinator +
    /// helper processes.
    pub fn register_owned_pid(&self, pid: u32) {
        if let Ok(mut owned) = self.owned.lock() {
            if !owned.pids.contains(&pid) {
                owned.pids.push(pid);
            }
        }
    }

    /// 0.5.43 debt-sweep (§6.1): register an exact test-owned tmux
    /// socket. Drop runs `tmux -S <socket> kill-server` on JUST that
    /// path, then removes the socket file. Never scans `/private/tmp/
    /// tmux-*` or `ta-*` for stragglers — foreign sockets remain
    /// untouched (verified by RED
    /// `hermetic_drop_cleans_exact_owned_resources_and_preserves_foreign_server`).
    pub fn register_owned_tmux_socket(&self, socket: &Path) {
        assert_fixture_owned_tmux_socket(&self.root, socket);
        if let Ok(mut owned) = self.owned.lock() {
            if !owned.tmux_sockets.iter().any(|entry| entry == socket) {
                owned.tmux_sockets.push(socket.to_path_buf());
            }
        }
    }

    pub fn run_cli(&self, cwd: &Path, args: &[&str]) -> Output {
        self.run_cli_env(cwd, args, &[])
    }

    pub fn run_cli_env(&self, cwd: &Path, args: &[&str], extra_env: &[(&str, &str)]) -> Output {
        let mut command = Command::new(test_binary_path());
        command.args(args).current_dir(cwd);
        self.configure_command(&mut command);
        for (key, value) in extra_env {
            command.env(key, value);
        }
        command.output().expect("run team-agent CLI")
    }

    pub fn with_env(&self, key: &'static str, value: &str) -> EnvOverride {
        let previous = std::env::var(key).ok();
        unsafe {
            std::env::set_var(key, value);
        }
        EnvOverride { key, previous }
    }

    pub fn scrub_tmux(&self) {
        unsafe {
            std::env::remove_var("TMUX");
            std::env::remove_var("TMUX_PANE");
        }
    }

    pub fn assert_no_real_tmux(&self) {
        assert!(
            std::env::var_os("TMUX").is_none() && std::env::var_os("TMUX_PANE").is_none(),
            "HermeticTestEnv expected TMUX/TMUX_PANE scrubbed"
        );
    }

    pub fn assert_path_under_root(&self, path: &Path) {
        let normalized = if path.exists() {
            std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
        } else {
            path.to_path_buf()
        };
        assert!(
            normalized.starts_with(&self.root),
            "path escaped hermetic root: path={} root={}",
            normalized.display(),
            self.root.display()
        );
    }

    pub fn registry_entries(&self) -> Vec<(PathBuf, Value)> {
        registry_entries_under(&self.home)
    }

    pub fn real_home_registry_snapshot() -> RegistrySnapshot {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let entries = home
            .as_deref()
            .map(registry_entry_texts_under)
            .unwrap_or_default();
        RegistrySnapshot { home, entries }
    }

    pub fn assert_real_registry_unchanged(&self, before: RegistrySnapshot) {
        let after = RegistrySnapshot {
            entries: before
                .home
                .as_deref()
                .map(registry_entry_texts_under)
                .unwrap_or_default(),
            home: before.home.clone(),
        };
        assert_eq!(
            before.entries, after.entries,
            "real HOME registry changed during hermetic test"
        );
    }
}

fn assert_fixture_owned_tmux_socket(root: &Path, socket: &Path) {
    let ambient = std::env::var_os("TMUX").and_then(|value| {
        let socket = value.to_str()?.split(',').next()?;
        (!socket.is_empty()).then(|| PathBuf::from(socket))
    });
    assert_ne!(
        ambient.as_deref(),
        Some(socket),
        "refusing to register ambient TMUX endpoint as test-owned: {}",
        socket.display()
    );
    let fixture_named = socket
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with("ta43-"));
    assert!(
        socket.is_absolute() && socket.exists() && (socket.starts_with(root) || fixture_named),
        "tmux endpoint must already exist and have fixture provenance: socket={} root={}",
        socket.display(),
        root.display()
    );
}

impl Drop for HermeticTestEnv {
    fn drop(&mut self) {
        // 0.5.43 debt-sweep (§6.1) Drop order — exact-owned only, no
        // host scan: (1) stop exact registered pids, (2) kill exact
        // registered tmux servers + delete socket files, (3) restore
        // env, (4) remove hermetic root. `TEAM_AGENT_KEEP_TEST_PROCESSES`
        // + `TEAM_AGENT_KEEP_TEST_TMP` are the loud debug escapes;
        // both print a stderr breadcrumb so skipped cleanup is
        // observable (the ledger explicitly forbids silent skip).
        let keep_procs = std::env::var("TEAM_AGENT_KEEP_TEST_PROCESSES").as_deref() == Ok("1");
        let keep_tmp = std::env::var("TEAM_AGENT_KEEP_TEST_TMP").as_deref() == Ok("1");
        let mut owned = self
            .owned
            .lock()
            .ok()
            .map(|mut guard| std::mem::take(&mut *guard))
            .unwrap_or_default();
        if keep_procs {
            eprintln!(
                "TEAM_AGENT_KEEP_TEST_PROCESSES=1 — skipping exact-owned pid/tmux cleanup for {} pids, {} sockets",
                owned.pids.len(),
                owned.tmux_sockets.len()
            );
        } else {
            for pid in owned.pids.drain(..) {
                let _ = Command::new("kill").arg(pid.to_string()).output();
                wait_for_pid_exit(pid);
            }
            for socket in owned.tmux_sockets.drain(..) {
                if let Some(socket_str) = socket.to_str() {
                    let tmux = self.caller_tmux.as_deref().unwrap_or_else(|| Path::new("tmux"));
                    let _ = Command::new(tmux)
                        .args(["-S", socket_str, "kill-server"])
                        .output();
                }
                let _ = std::fs::remove_file(&socket);
            }
        }
        self.tmux_root.close();
        for (key, value) in self.previous.drain(..).rev() {
            unsafe {
                if let Some(value) = value {
                    std::env::set_var(key, value);
                } else {
                    std::env::remove_var(key);
                }
            }
        }
        if keep_tmp {
            eprintln!(
                "TEAM_AGENT_KEEP_TEST_TMP=1 — preserving hermetic root: {}",
                self.root.display()
            );
        } else {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }
}

fn wait_for_pid_exit(pid: u32) {
    for _ in 0..20 {
        let alive = Command::new("kill")
            .args(["-0", &pid.to_string()])
            .output()
            .map(|output| output.status.success())
            .unwrap_or(false);
        if !alive {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
}

impl Drop for EnvOverride {
    fn drop(&mut self) {
        unsafe {
            if let Some(value) = &self.previous {
                std::env::set_var(self.key, value);
            } else {
                std::env::remove_var(self.key);
            }
        }
    }
}

fn registry_entries_under(home: &Path) -> Vec<(PathBuf, Value)> {
    registry_entry_texts_under(home)
        .into_iter()
        .map(|(path, text)| {
            let value = serde_json::from_str(&text)
                .unwrap_or_else(|error| panic!("parse registry entry {}: {error}", path.display()));
            (path, value)
        })
        .collect()
}

fn registry_entry_texts_under(home: &Path) -> Vec<(PathBuf, String)> {
    let dir = home.join(".team-agent/leaders");
    let Ok(read_dir) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut entries = read_dir
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("json"))
        .map(|path| {
            let text = std::fs::read_to_string(&path)
                .unwrap_or_else(|error| panic!("read registry entry {}: {error}", path.display()));
            (path, text)
        })
        .collect::<Vec<_>>();
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    entries
}
