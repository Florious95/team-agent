#![allow(dead_code)]
use serde_json::{Value, json};
use std::{
    fs::{self, File},
    io::Read,
    os::unix::{
        fs::{FileTypeExt, PermissionsExt, symlink},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
    time::{Duration, Instant},
};
const BIN: &str = env!("CARGO_BIN_EXE_team-agent");
static NEXT: AtomicUsize = AtomicUsize::new(0);
pub fn write(p: &Path, s: impl AsRef<[u8]>) {
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, s).unwrap()
}
fn script(p: &Path, s: &str) {
    write(p, s);
    fs::set_permissions(p, fs::Permissions::from_mode(0o700)).unwrap()
}
pub struct Case {
    pub root: PathBuf,
    pub ws: PathBuf,
    pub tmux: PathBuf,
    path: String,
    pub caller: PathBuf,
    native: Option<std::process::Child>,
    check_residue: bool,
}
pub struct ResultText {
    pub ok: bool,
    pub text: String,
}
impl ResultText {
    pub fn expect(&self) {
        assert!(self.ok, "CLI refused: {}", self.text)
    }
}
#[path = "../../support/hermetic.rs"]
mod terminal;

impl Case {
    pub fn new() -> Self {
        let base = std::env::temp_dir().canonicalize().unwrap();
        let root = base.join(format!(
            "q{:x}-{:x}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        let ws = root.join("w");
        for d in ["w", "h", "b", "n", "records", "calls", "s"] {
            fs::create_dir(root.join(d)).unwrap()
        }
        let caller = root.join("s/c");
        assert!(
            caller.as_os_str().len() + 30 < 103,
            "private socket root too long"
        );
        let tmux = std::env::split_paths(&std::env::var_os("PATH").unwrap())
            .map(|d| d.join("tmux"))
            .find(|p| p.is_file())
            .expect("public tmux");
        let path = format!(
            "{}:{}:/usr/bin:/bin",
            root.join("b").display(),
            root.join("n").display()
        );
        let case = Self {
            root,
            ws,
            tmux,
            path,
            caller,
            native: None,
            check_residue: false,
        };
        let shim = include_str!("provider.sh");
        for name in ["pi", "claude", "copilot", "codex", "grok", "kiro-cli"] {
            script(&case.root.join("b").join(name), shim)
        }
        for name in ["grok", "kiro-cli"] {
            symlink("/bin/sleep", case.root.join("n").join(name)).unwrap()
        }
        let sockroot = case.root.join("s");
        let endpoint = sockroot.join(format!("tmux-{}", unsafe { libc::geteuid() }));
        fs::create_dir(&endpoint).unwrap();
        fs::set_permissions(&endpoint, fs::Permissions::from_mode(0o700)).unwrap();
        // Map all implicit/default probes and named sockets into this case, even if a child
        // clears TMUX_TMPDIR. The native host supplies its own already-scoped -S endpoint.
        script(
            &case.root.join("b/tmux"),
            &format!(
                r#"#!/bin/sh
set -eu
real='{}'
flags=
while [ "$#" -gt 0 ]; do
 case "$1" in
 -V) exec "$real" -V;;
 -u|-N) flags="$flags $1"; shift;;
 -f) shift 2;;
 -S) socket=$2; shift 2; break;;
 -L) case "$2" in */*) exit 89;; esac; socket='{}/'"$2"; shift 2; break;;
 *) break;;
 esac
done
socket=${{socket:-'{}'}}
case "$socket" in '{}'/*) exec "$real" -u $flags -f /dev/null -S "$socket" "$@";; *) echo 'foreign socket refused' >&2; exit 89;; esac
"#,
                case.tmux.display(),
                endpoint.display(),
                case.caller.display(),
                case.root.display()
            ),
        );
        let socket = case.root.join("cli");
        case.tm(&[
            "new-session",
            "-d",
            "-s",
            "caller",
            "python3",
            "-I",
            "-c",
            terminal::HermeticTestEnv::PANE_DRIVER,
            socket.to_str().unwrap(),
        ])
        .expect();
        let until = std::time::Instant::now() + Duration::from_secs(10);
        while !socket.exists() {
            assert!(std::time::Instant::now() < until, "owned caller not ready");
            std::thread::sleep(Duration::from_millis(15));
        }
        case
    }
    fn command(&self, program: &Path) -> Command {
        let mut c = Command::new(program);
        c.env_clear()
            .env("HOME", self.root.join("h"))
            .env("TEAM_AGENT_TEST_TMP", &self.root)
            .env("TMUX_TMPDIR", self.root.join("s"))
            .env("TMPDIR", &self.root)
            .env("PATH", &self.path)
            .env("SHELL", "/bin/sh")
            .env("TERM", "xterm-256color")
            .env(
                "LANG",
                if cfg!(target_os = "macos") {
                    "en_US.UTF-8"
                } else {
                    "C.UTF-8"
                },
            )
            .current_dir(&self.ws);
        c
    }
    pub fn run(&self, mut c: Command) -> ResultText {
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let log = self.root.join(format!("log{id}"));
        let file = File::create(&log).unwrap();
        c.process_group(0)
            .stdin(Stdio::null())
            .stdout(file.try_clone().unwrap())
            .stderr(file);
        let mut child = c.spawn().unwrap();
        let deadline = Instant::now() + Duration::from_secs(18);
        let status = loop {
            if let Some(s) = child.try_wait().unwrap() {
                break s;
            }
            if Instant::now() > deadline {
                unsafe {
                    libc::kill(-(child.id() as i32), libc::SIGKILL);
                }
                let _ = child.wait();
                panic!(
                    "child deadline: {c:?} log={}",
                    fs::read_to_string(&log).unwrap_or_default()
                )
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        let mut bytes = Vec::new();
        File::open(log).unwrap().read_to_end(&mut bytes).unwrap();
        ResultText {
            ok: status.success(),
            text: String::from_utf8_lossy(&bytes).into_owned(),
        }
    }
    pub fn tm(&self, args: &[&str]) -> ResultText {
        let mut c = self.command(&self.tmux);
        c.args(["-f", "/dev/null", "-S"])
            .arg(&self.caller)
            .args(args);
        self.run(c)
    }
    pub fn cli(&self, args: &[&str]) -> ResultText {
        let mut c = self.command(Path::new("python3"));
        c.args(["-I", "-c", terminal::HermeticTestEnv::PANE_CLIENT])
            .arg(self.root.join("cli"))
            .arg(BIN);
        c.env("TMUX", format!("{},0,0", self.caller.display()))
            .env("TMUX_PANE", "%0")
            .env("CLAUDECODE", "stale")
            .env("PI_SESSION_ID", "stale")
            .env("KIRO_CHAT_UI", "stale")
            .args(args);
        self.run(c)
    }
    #[cfg(target_os = "macos")]
    pub fn native_receipt(&mut self, p: &str, bin: &str) -> (Vec<String>, String) {
        self.docs(&[("worker", p)]);
        if p == "grok" {
            write(
                &self.ws.join(".grok/config.toml"),
                "fixture_marker = 'unchanged'\n",
            )
        }
        let log = self.root.join("native.log");
        let file = File::create(&log).unwrap();
        let mut c = self.command(Path::new(BIN));
        c.env("TMUX", format!("{},0,0", self.caller.display()))
            .env("TMUX_PANE", "%0")
            .env("KIRO_CHAT_UI", "stale")
            .env("XAI_API_KEY", "stale")
            .env("GROK_API_KEY", "stale")
            .args(["start", "--from", ".", "--workspace", ".", "--json"])
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(file.try_clone().unwrap())
            .stderr(file);
        self.native = Some(c.spawn().unwrap());
        self.check_residue = true;
        let dest = self.root.join(format!("records/{bin}.worker"));
        let deadline = Instant::now() + Duration::from_secs(14);
        while !dest.exists() {
            if self.native.as_mut().unwrap().try_wait().unwrap().is_some()
                || Instant::now() > deadline
            {
                panic!(
                    "native launch receipt not recorded: {}",
                    fs::read_to_string(&log).unwrap()
                )
            }
            std::thread::sleep(Duration::from_millis(8));
        }
        let rec = self.record(bin, "worker");
        let config = fs::read_to_string(dest.with_extension("worker.config"))
            .expect("config at native exec");
        self.stop_native();
        (rec, config)
    }
    fn stop_native(&mut self) {
        if let Some(mut child) = self.native.take() {
            unsafe {
                libc::kill(-(child.id() as i32), libc::SIGKILL);
            }
            let _ = child.wait();
        }
    }
    pub fn leader(&self, name: &str) -> ResultText {
        let script_file = self.root.join("leader.sh");
        let log = self.root.join("leader.log");
        let provider_args = if name == "pi" {
            "--model anthropic/claude-sonnet-4-6"
        } else {
            "--matrix-tail 'two words'"
        };
        script(
            &script_file,
            &format!(
                "#!/bin/sh\ncd '{}'\nexport TEAM_AGENT_ID=dirty TEAM_AGENT_AGENT_ID=dirty TEAM_AGENT_OWNER_TEAM_ID=dirty\n'{}' '{}' --external-leader --json -- {} >'{}' 2>&1\necho $? >'{}/code'\n'{}' -f /dev/null -S '{}' wait-for -S done\n",
                self.ws.display(),
                BIN,
                name,
                provider_args,
                log.display(),
                self.root.display(),
                self.tmux.display(),
                self.caller.display()
            ),
        );
        self.tm(&[
            "new-window",
            "-d",
            "-t",
            "caller",
            script_file.to_str().unwrap(),
        ])
        .expect();
        self.tm(&["wait-for", "done"]).expect();
        ResultText {
            ok: fs::read_to_string(self.root.join("code")).unwrap().trim() == "0",
            text: fs::read_to_string(log).unwrap(),
        }
    }
    pub fn docs(&self, roles: &[(&str, &str)]) {
        write(
            &self.ws.join("TEAM.md"),
            "---\nname: t9\nobjective: launch receipts\n---\n",
        );
        for (id, p) in roles {
            let model = match *p {
                "grok" | "kiro" => "model: mock\n",
                _ => "",
            };
            write(
                &self.ws.join(format!("agents/{id}.md")),
                format!(
                    "---\nname: {id}\nrole: {id}\nprovider: {p}\n{model}auth_mode: subscription\ntools: [mcp_team]\n---\n\nROLE_MARKER_{id}\n"
                ),
            )
        }
    }
    pub fn start(&self) -> ResultText {
        self.cli(&["start", "--from", ".", "--workspace", ".", "--json"])
    }
    pub fn seat(&self, verb: &str, id: &str, extra: &[&str]) -> ResultText {
        let mut a = vec![verb, id, "--team", "t9", "--workspace", ".", "--json"];
        a.extend(extra);
        self.cli(&a)
    }
    pub fn state(&self) -> Value {
        let p = self.ws.join(".team/runtime/state.json");
        serde_json::from_slice(&fs::read(p).unwrap()).unwrap()
    }
    pub fn row(&self, id: &str) -> Value {
        self.state()["teams"]["t9"]["agents"][id].clone()
    }
    pub fn live_panes(&self) -> Vec<String> {
        let s = self.state();
        let endpoint = Path::new(s["teams"]["t9"]["tmux_socket"].as_str().unwrap());
        assert!(endpoint.starts_with(self.root.join("s")));
        let mut cmd = self.command(&self.tmux);
        cmd.args(["-f", "/dev/null", "-S"]).arg(endpoint).args([
            "list-panes",
            "-a",
            "-F",
            "#{pane_id}:#{pane_dead}",
        ]);
        let out = self.run(cmd);
        out.expect();
        out.text
            .lines()
            .filter_map(|line| line.strip_suffix(":0").map(str::to_string))
            .collect()
    }
    pub fn patch(&self, id: &str, extra: Value) {
        let mut s = self.state();
        for path in [format!("/agents/{id}"), format!("/teams/t9/agents/{id}")] {
            let row = s
                .pointer_mut(&path)
                .expect("seeded row")
                .as_object_mut()
                .unwrap();
            row.extend(extra.as_object().unwrap().clone())
        }
        write(
            &self.ws.join(".team/runtime/state.json"),
            serde_json::to_vec(&s).unwrap(),
        )
    }
    pub fn record(&self, p: &str, id: &str) -> Vec<String> {
        let path = self.root.join(format!("records/{p}.{id}"));
        let deadline = Instant::now() + Duration::from_secs(2);
        while !path.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        let bytes = fs::read(path).unwrap_or_else(|e| {
            panic!(
                "missing {p}.{id} receipt: {e}; records={:?}",
                fs::read_dir(self.root.join("records"))
                    .unwrap()
                    .map(|x| x.unwrap().file_name())
                    .collect::<Vec<_>>()
            )
        });
        let mut v: Vec<_> = bytes
            .split(|s| *s == 0)
            .map(|v| String::from_utf8(v.into()).unwrap())
            .collect();
        assert_eq!(v.pop().as_deref(), Some(""));
        v
    }
    pub fn historical(&self, p: &str, running: bool) {
        self.docs(&[("old", "copilot"), ("peer", "copilot")]);
        let start = self.start();
        assert!(
            !self.row("old").is_null(),
            "historical fixture start: {}",
            start.text
        );
        if !running {
            self.seat("stop-agent", "old", &[]).expect();
            // Old spec-only workspaces predate role documents. A modern role would
            // be recompiled on reset and diagnose migration instead of this row.
            fs::remove_file(self.ws.join("TEAM.md")).unwrap();
            fs::remove_file(self.ws.join("agents/old.md")).unwrap();
        }
        let spec = self.ws.join(".team/runtime/t9/team.spec.yaml");
        let spec_text = fs::read_to_string(&spec).unwrap();
        // Both rows are represented in the old spec; only the target is restarted.
        write(
            &spec,
            spec_text.replacen("provider: \"copilot\"", &format!("provider: \"{p}\""), 1),
        );
        self.patch("old",json!({"provider":p,"session_id":null,"rollout_path":null,"capture_state":"not_applicable"}));
        for dir in ["mcp/t9/old.json", "provider-env/old.env"] {
            let path = self.ws.join(".team/runtime").join(dir);
            if path.exists() {
                fs::remove_file(path).unwrap()
            }
        }
    }
}
impl Drop for Case {
    fn drop(&mut self) {
        self.stop_native();
        // Stop only the coordinator whose metadata and run workspace this fixture owns.
        if self.ws.join(".team/runtime/coordinator.pid").is_file() {
            let _ = team_agent::coordinator::stop_coordinator(
                &team_agent::coordinator::WorkspacePath::new(self.ws.clone()),
            );
        }
        fn sockets(p: &Path, v: &mut Vec<PathBuf>) {
            if let Ok(es) = fs::read_dir(p) {
                for e in es.flatten() {
                    if let Ok(t) = e.file_type() {
                        if t.is_socket() {
                            v.push(e.path())
                        } else if t.is_dir() {
                            sockets(&e.path(), v)
                        }
                    }
                }
            }
        }
        let mut all = vec![];
        sockets(&self.root.join("s"), &mut all);
        for sock in all {
            let mut c = self.command(&self.tmux);
            c.args(["-f", "/dev/null", "-S"])
                .arg(sock)
                .arg("kill-server");
            let _ = self.run(c);
        }
        if self.check_residue {
            // Filter in the pipe: never retain another workspace's process arguments.
            // Pass the prefix as environment, not an argv that would match our own query.
            let mut ps = self.command(Path::new("sh"));
            ps.env("WP_T9_CASE",&self.root).args(["-c",r#"ps -axo pid=,command= | awk 'index($0, ENVIRON["WP_T9_CASE"] "/") {print} END {if (!NR) exit 1}'"#]);
            let result = self.run(ps);
            let remains: Vec<_> = result
                .text
                .lines()
                .filter(|l| l.contains(self.root.to_str().unwrap()))
                .collect();
            if !result.ok || !remains.is_empty() {
                if std::thread::panicking() {
                    eprintln!("native residue: {remains:?}")
                } else {
                    panic!("native residue: {remains:?}")
                }
            }
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}
