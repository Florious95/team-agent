#[path = "../../support/hermetic.rs"]
mod terminal;
use serde_json::{json, Value};
use std::env;
use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

pub const TEAM: &str = "route";
pub const SESSION: &str = "old-team-session";
pub const WORKER_PANE: &str = "%987";
pub const MARKER: &str = "prior-marker";

pub struct Case {
    root: PathBuf,
    pub ws: PathBuf,
    pub old: PathBuf,
    pub candidate: PathBuf,
    pub pane: String,
    tmux_env: String,
    real: PathBuf,
    servers: Vec<PathBuf>,
}

impl Case {
    pub fn new() -> Self {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let root = env::temp_dir().canonicalize().unwrap().join(format!(
            "w5-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        for dir in ["w", "bin", "empty", "h", "t", "x"] {
            fs::create_dir(root.join(dir)).unwrap();
        }
        let real = env::split_paths(&env::var_os("PATH").unwrap())
            .map(|p| p.join("tmux"))
            .find(|p| {
                p.metadata()
                    .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            })
            .expect("real tmux required")
            .canonicalize()
            .unwrap();
        let shim = root.join("bin/tmux");
        fs::write(&shim, include_bytes!("tmux.sh")).unwrap();
        fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).unwrap();
        let mut case = Self {
            ws: root.join("w"),
            candidate: root.join("c"),
            old: root.join("o"),
            root,
            real,
            pane: String::new(),
            tmux_env: String::new(),
            servers: Vec::new(),
        };
        let sock = case.candidate.clone();
        let info = case.server(&sock, "caller");
        let (pane, context) = info
            .split_once('|')
            .unwrap_or_else(|| panic!("real candidate pane and server identity: {info:?}"));
        case.pane = pane.to_owned();
        case.tmux_env = format!("{},{}", sock.display(), context);
        let deadline = Instant::now() + Duration::from_secs(12);
        while !case.root.join("caller.sock").exists() {
            assert!(Instant::now() < deadline, "caller did not start");
            std::thread::sleep(Duration::from_millis(20));
        }
        case
    }

    fn command(&self, exe: &OsStr) -> Command {
        let mut cmd = Command::new(exe);
        let path = env::join_paths(
            std::iter::once(self.root.join("bin"))
                .chain(env::split_paths(&env::var_os("PATH").unwrap())),
        )
        .unwrap();
        cmd.env_clear()
            .current_dir(&self.ws)
            .env("PATH", path)
            .env("HOME", self.root.join("h"))
            .env("SHELL", "/bin/sh")
            .env("LC_ALL", "C")
            .env("TERM", "xterm")
            .env("TMUX_TMPDIR", self.root.join("t"))
            .env("TMPDIR", self.root.join("t"))
            .env("TEAM_AGENT_TEST_TMP", self.root.join("t"));
        for key in [
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
            "XDG_CACHE_HOME",
            "XDG_STATE_HOME",
            "XDG_RUNTIME_DIR",
        ] {
            cmd.env(key, self.root.join("x"));
        }
        cmd
    }

    // Redirect to files: neither full pipe buffers nor inherited pipes can defeat this deadline.
    fn run(&self, cmd: &mut Command) -> Output {
        let (out, err) = (self.root.join("stdout"), self.root.join("stderr"));
        let mut child = cmd
            .stdin(Stdio::null())
            .stdout(fs::File::create(&out).unwrap())
            .stderr(fs::File::create(&err).unwrap())
            .spawn()
            .expect("spawn fixture client");
        let deadline = Instant::now() + Duration::from_secs(16);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("fixture client exceeded 16 s deadline: {cmd:?}");
            }
            std::thread::sleep(Duration::from_millis(2)); // deadline polling only
        };
        Output {
            status,
            stdout: fs::read(out).unwrap(),
            stderr: fs::read(err).unwrap(),
        }
    }

    pub fn tmux(&self, socket: &Path, args: &[&str]) -> String {
        let out = self.run(
            self.command(self.real.as_os_str())
                .args(["-f", "/dev/null", "-S"])
                .arg(socket)
                .args(args),
        );
        assert!(out.status.success(), "private tmux {args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap().trim_end().to_owned()
    }

    fn server(&mut self, socket: &Path, session: &str) -> String {
        assert!(
            socket.as_os_str().len() < 100,
            "private tmux socket path must be under 100 bytes"
        );
        self.servers.push(socket.to_owned());
        self.tmux(
            socket,
            &[
                "new-session",
                "-d",
                "-s",
                session,
                "-P",
                "-F",
                "#{pane_id}|#{pid},#{session_id}",
                "python3",
                "-I",
                "-c",
                terminal::HermeticTestEnv::PANE_DRIVER,
                self.root.join(format!("{session}.sock")).to_str().unwrap(),
            ],
        )
        .replace(",$", ",")
    }

    pub fn live_old(&mut self) {
        let old = self.old.clone();
        self.server(&old, SESSION);
    }

    pub fn seed(&self, receiver_socket: &Path) {
        let row = json!({"session_name":SESSION, "tmux_endpoint":self.old, "tmux_socket":self.old,
            "team_dir":self.ws, "agents":{"worker":{"id":"worker","status":"stopped","provider":"fake","window":"worker","pane_id":WORKER_PANE}},
            "leader_receiver":{"status":"attached","mode":"direct_tmux","provider":"codex","pane_id":self.pane,"tmux_socket":receiver_socket,"owner_epoch":7,"leader_session_uuid":"test-lease"},
            "team_owner":{"provider":"codex","pane_id":self.pane,"tmux_socket":receiver_socket,"owner_epoch":7,"leader_session_uuid":"test-lease"},
            "topology_convergence":{"status":MARKER}});
        let mut state = row.clone();
        state["active_team_key"] = json!(TEAM);
        state["teams"][TEAM] = row;
        let path = self.ws.join(".team/runtime/state.json");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, serde_json::to_vec(&state).unwrap()).unwrap();
    }

    pub fn state(&self) -> Value {
        serde_json::from_slice(&fs::read(self.ws.join(".team/runtime/state.json")).unwrap())
            .unwrap()
    }

    pub fn cli(&self, args: &[&str], fault: Option<&Path>, empty_path: bool) -> Output {
        fs::write(self.root.join("trace"), "").unwrap();
        let python = env::split_paths(&env::var_os("PATH").unwrap())
            .map(|dir| dir.join("python3"))
            .find(|path| path.is_file())
            .unwrap();
        let mut cmd = self.command(python.as_os_str());
        cmd.args(["-I", "-c", terminal::HermeticTestEnv::PANE_CLIENT])
            .arg(self.root.join("caller.sock"))
            .arg(env!("CARGO_BIN_EXE_team-agent"))
            .args(args)
            .arg("--workspace")
            .arg(&self.ws)
            .args(["--team", TEAM])
            .env("TMUX", &self.tmux_env)
            .env("TMUX_PANE", &self.pane)
            .env("REAL_TMUX", &self.real)
            .env("TRACE", self.root.join("trace"))
            .env("FAULT", fault.unwrap_or(Path::new("")));
        if empty_path {
            cmd.env("PATH", self.root.join("empty"));
        }
        self.run(&mut cmd)
    }

    pub fn claim(&self, fault: Option<&Path>) -> Value {
        let output = self.cli(
            &["claim-leader", "--confirm", "--detail", "--json"],
            fault,
            false,
        );
        assert!(output.status.success(), "claim must exit zero: {output:?}");
        let body: Value = serde_json::from_slice(&output.stdout).expect("claim receipt JSON");
        assert_eq!(body["ok"], true, "claim must report ok:true: {body}");
        assert!(
            body["topology_convergence"].is_object(),
            "claim must include topology_convergence object: {body}"
        );
        body["topology_convergence"].clone()
    }

    pub fn trace(&self) -> String {
        fs::read_to_string(self.root.join("trace")).unwrap()
    }
    pub fn probe_argv(&self, socket: &Path, action: &str) -> Vec<String> {
        self.trace()
            .lines()
            .find_map(|line| {
                let (tag, args) = line.split_once('\t')?;
                let args: Vec<_> = args.split('\t').collect();
                (tag == action
                    && args
                        .windows(2)
                        .any(|w| w == ["-S", socket.to_str().unwrap()])
                    && args.iter().any(|a| matches!(*a, "list-sessions" | "ls")))
                .then(|| args.into_iter().map(str::to_owned).collect())
            })
            .unwrap_or_default()
    }

    pub fn check_candidate_forwarded(&self) {
        let argv = self.probe_argv(&self.candidate, "forward");
        assert!(
            !argv.is_empty(),
            "candidate list-sessions must be forwarded"
        );
        // The shim execs real tmux; independently replay its exact argv on the still-owned server.
        assert!(
            self.run(self.command(self.real.as_os_str()).args(argv))
                .status
                .success(),
            "forwarded candidate list-sessions must succeed"
        );
    }

    pub fn check_kept(&self, row: &Value) {
        let label = |v: &Value| match v.as_str() {
            Some(s) if s == self.old.to_str().unwrap() => "OLD".to_owned(),
            Some(s) if s == self.candidate.to_str().unwrap() => "CANDIDATE".to_owned(),
            _ => format!(
                "OTHER({})",
                v.to_string().replace(self.root.to_str().unwrap(), "<root>")
            ),
        };
        for key in ["tmux_endpoint", "tmux_socket"] {
            assert_eq!(
                label(&row[key]),
                "OLD",
                "binding endpoint changed on insufficient old-endpoint evidence"
            );
        }
        assert!(
            row["topology_convergence"] == json!({"status": MARKER}),
            "prior marker changed"
        );
        let worker = &row["agents"]["worker"];
        assert!(
            worker.get("pane_id").is_some(),
            "worker pane binding removed"
        );
        assert!(
            worker["pane_id"] == WORKER_PANE,
            "worker pane binding replaced"
        );
    }
}

impl Drop for Case {
    fn drop(&mut self) {
        for socket in &self.servers {
            self.run(
                self.command(self.real.as_os_str())
                    .arg("-S")
                    .arg(socket)
                    .arg("kill-server"),
            );
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}
