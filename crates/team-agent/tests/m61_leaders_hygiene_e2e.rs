// r6-hermetic-static-guard: real-machine isolation. Every process starts from env_clear with a private
// HOME, TMUX_TMPDIR and TMPDIR under this test's own root; TMUX and TMUX_PANE only ever name that root's
// own tmux servers, and TEAM_AGENT_WORKSPACE is never inherited.
//! M61: what `team-agent leaders` shows. The default view lists every team that can still be worked with. When
//! that is too long to print it lists none and says how to narrow it (M75). A team that was closed, or whose leader pane is back at a plain
//! shell, is not in it. A live leader is, whether or not any of its members still runs (M66).
//!
//! Every leader is a real one: a `pi` started from an interactive bash or by `team-agent pi`, bound by the
//! real CLI, with members started and stopped by the real CLI. `pi` is a shell wrapper around a node process
//! titled `pi`, so tmux shows `bash` both while Pi runs and after it has exited: the pane's command name
//! alone cannot tell the two apart. No state or registry file is edited and no model is called.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use serde_json::{json, Value};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const NO_PI: &str = "no Pi on the pane tty";
/// Enough leaders for the JSON listing, but not the text, to pass the output limit.
const MANY: usize = 24;
const LIMIT: usize = 8192;

/// Runs the commands a test hands it, as Pi's own tool shell would, until told to quit.
const PI_JS: &str = r#"
process.title = 'pi';
const fs = require('node:fs'), path = require('node:path');
const { spawnSync } = require('node:child_process');
const dir = path.join(process.env.HOME, 'pi', path.basename(process.cwd()));
const put = (name, value) => {
  fs.writeFileSync(path.join(dir, name + '.tmp'), JSON.stringify(value));
  fs.renameSync(path.join(dir, name + '.tmp'), path.join(dir, name));
};
const session = process.argv.indexOf('--session-id');
const env = { ...process.env };
if (session > 0) env.PI_SESSION_ID = process.argv[session + 1];
fs.mkdirSync(dir, { recursive: true });
put('ready', { pid: process.pid, socket: process.env.TMUX.split(',')[0], pane: process.env.TMUX_PANE });
setTimeout(() => process.exit(9), 300000);
setInterval(() => {
  const file = path.join(dir, 'request');
  if (!fs.existsSync(file)) return;
  const argv = JSON.parse(fs.readFileSync(file));
  fs.unlinkSync(file);
  if (!argv.length) process.exit(0);
  const run = spawnSync('team-agent', argv, { env, encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'] });
  put('reply', { code: run.status, stdout: run.stdout, stderr: run.stderr });
}, 30);
"#;

fn which(name: &str) -> PathBuf {
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .chain(["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"].map(PathBuf::from))
        .map(|dir| dir.join(name))
        .find(|path| path.is_file())
        .unwrap_or_else(|| panic!("{name} is required"))
}

#[track_caller]
fn wait<T>(what: &str, mut probe: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(value) = probe() {
            return value;
        }
        assert!(Instant::now() < deadline, "fixture: timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn read(path: &Path) -> Option<Value> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// Runs to completion. Children are created one at a time: macOS cannot create a close-on-exec pipe in
/// one step, so a tmux server started by one thread could keep another thread's output pipe open for good.
fn run(command: &mut Command) -> Output {
    static SPAWN: Mutex<()> = Mutex::new(());
    let child = {
        let _one = SPAWN.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap()
    };
    child.wait_with_output().unwrap()
}

struct Rig {
    root: PathBuf,
    socket: PathBuf,
}

struct Leader<'a> {
    rig: &'a Rig,
    ws: PathBuf,
    socket: String,
    pane: String,
}

impl Drop for Rig {
    fn drop(&mut self) {
        let mut dirs = vec![self.root.clone()];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                match entry.file_type() {
                    Ok(kind) if kind.is_dir() => dirs.push(entry.path()),
                    Ok(kind) if kind.is_socket() => {
                        run(Command::new("tmux").arg("-S").arg(entry.path()).arg("kill-server"));
                    }
                    _ => {}
                }
            }
        }
        run(Command::new("pkill").args(["-KILL", "-f"]).arg(&self.root));
        for _ in 0..50 {
            if std::fs::remove_dir_all(&self.root).is_ok() || !self.root.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

impl Rig {
    /// `run` starts the native Pi in the user's `pi` wrapper: "" as a child, "exec" in the wrapper's place.
    fn new(run: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let raw = PathBuf::from("/tmp").join(format!("m61-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        for dir in ["home", "bin", "tmp", "tt"] {
            std::fs::create_dir_all(raw.join(dir)).unwrap();
        }
        let root = raw.canonicalize().unwrap();
        std::fs::write(root.join("pi.js"), PI_JS).unwrap();
        let wrapper = root.join("bin/pi");
        std::fs::write(&wrapper, format!(
            "#!/bin/bash\ncase \"$1\" in\n--version) echo 1.6.0; exit;;\n--list-models) printf 'provider  model  context\\nfake  fake-model  1000\\n'; exit;;\nesac\n{run} '{}' '{}' \"$@\"\n",
            which("node").display(), root.join("pi.js").display())).unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_team-agent"), root.join("bin/team-agent")).unwrap();
        Self { socket: root.join("user.sock"), root }
    }

    fn command(&self, program: impl AsRef<std::ffi::OsStr>) -> Command {
        let mut command = Command::new(program);
        command.env_clear()
            .env("HOME", self.root.join("home"))
            .env("PATH", format!("{}:{}:/usr/bin:/bin:/usr/sbin:/sbin", self.root.join("bin").display(), which("tmux").parent().unwrap().display()))
            // The default view hides workspaces under the temp dir; these count as ordinary ones.
            .env("TMPDIR", self.root.join("tmp"))
            .env("TMUX_TMPDIR", self.root.join("tt"))
            .env("SHELL", "/bin/bash")
            .env("LANG", "en_US.UTF-8")
            .env("TERM", "xterm-256color")
            .env("USER", std::env::var("USER").unwrap_or_else(|_| "tester".into()));
        command
    }

    fn tmux(&self, socket: impl AsRef<std::ffi::OsStr>, args: &[&str]) -> Output {
        run(self.command("tmux").args(["-f", "/dev/null", "-S"]).arg(socket).args(args))
    }

    /// `team-agent` from a plain shell outside tmux.
    fn plain(&self, args: &[&str]) -> String {
        let out = run(self.command(env!("CARGO_BIN_EXE_team-agent")).current_dir(&self.root).args(args));
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    }

    /// The user opens a terminal in a new workspace and types `line`, which ends up starting Pi.
    fn open(&self, name: &str, line: &str) -> Leader<'_> {
        let ws = self.root.join(name);
        std::fs::create_dir_all(&ws).unwrap();
        let out = self.tmux(&self.socket, &["new-session", "-d", "-s", name, "-x", "200", "-y", "50", "-c", ws.to_str().unwrap(),
            "exec bash --noprofile --norc -i"]);
        assert!(out.status.success(), "{out:?}");
        self.tmux(&self.socket, &["send-keys", "-t", name, line, "Enter"]);
        let ready = wait("Pi to start", || read(&self.root.join("home/pi").join(name).join("ready")));
        let text = |key: &str| ready[key].as_str().unwrap().to_owned();
        Leader { rig: self, ws, socket: text("socket"), pane: text("pane") }
    }

    /// Pi typed at a bash prompt. Its first `start` creates the team and binds this pane as leader.
    fn pi(&self, name: &str) -> Leader<'_> {
        self.open(name, "pi")
    }

    /// The default listing in both faces.
    fn listing(&self) -> (Value, String) {
        let body = self.plain(&["leaders", "--json"]);
        (serde_json::from_str(&body).unwrap_or_else(|error| panic!("{error}: {body}")), self.plain(&["leaders"]))
    }
}

impl Leader<'_> {
    fn request(&self, argv: &[&str]) {
        let dir = self.rig.root.join("home/pi").join(self.ws.file_name().unwrap());
        std::fs::write(dir.join("next"), json!(argv).to_string()).unwrap();
        std::fs::rename(dir.join("next"), dir.join("request")).unwrap();
    }

    /// Run a command as this leader and require success.
    #[track_caller]
    fn ok(&self, argv: &[&str]) {
        let reply = self.rig.root.join("home/pi").join(self.ws.file_name().unwrap()).join("reply");
        let _ = std::fs::remove_file(&reply);
        self.request(argv);
        let done = wait(&format!("{argv:?}"), || read(&reply));
        assert_eq!(done["code"], 0, "fixture: {argv:?}: {done:#}");
    }

    fn state(&self) -> Value {
        read(&self.ws.join(".team/runtime/state.json")).unwrap()["teams"]["current"].clone()
    }

    fn member(&self, name: &str) -> Value {
        self.state()["agents"][name].clone()
    }

    fn start(&self, name: &str) {
        self.ok(&["start", name, "--provider", "fake", "--model", "fake", "--bypass", "false", "--json"]);
        wait("a running member", || (self.member(name)["status"] == "running" && self.member_pane(name)).then_some(()));
    }

    fn stop(&self, name: &str) {
        self.ok(&["stop", name, "--json"]);
        assert_eq!(self.member(name)["status"], "stopped", "fixture: {name}");
        assert!(!self.member_pane(name), "fixture: {name}'s pane is closed");
    }

    fn member_socket(&self) -> String {
        self.state()["tmux_socket"].as_str().unwrap_or(&self.socket).to_owned()
    }

    fn member_pane(&self, name: &str) -> bool {
        let out = self.rig.tmux(self.member_socket(), &["list-panes", "-a", "-F", "#{window_name} #{session_name}"]);
        let session = self.state()["session_name"].as_str().unwrap_or_default().to_owned();
        String::from_utf8_lossy(&out.stdout).lines().any(|line| line == format!("{name} {session}"))
    }

    /// The program tmux names for the leader pane, or None when the pane is gone.
    fn pane_command(&self) -> Option<String> {
        let out = self.rig.tmux(&self.socket, &["list-panes", "-a", "-F", "#{pane_id} #{pane_current_command}"]);
        String::from_utf8_lossy(&out.stdout).lines()
            .find_map(|line| line.strip_prefix(&format!("{} ", self.pane)).map(str::to_owned))
    }

    fn address(&self) -> String {
        format!("{}::current/leader", self.ws.display())
    }

    /// What a sender is told: does a live Pi sit in the leader pane?
    fn send(&self) -> Value {
        serde_json::from_str(&self.rig.plain(&["send", &self.address(), "hello", "--json"])).unwrap()
    }

    /// The user quits Pi and the pane stays, back at a shell, as in the field report.
    fn quit_pi(&self) {
        self.request(&[]);
        let receipt = wait("Pi to leave the pane", || {
            let receipt = self.send();
            receipt.to_string().contains(NO_PI).then_some(receipt)
        });
        assert_eq!(receipt["status"], "stored", "fixture: {receipt}");
        let command = self.pane_command();
        assert!(matches!(command.as_deref(), Some("bash" | "sh" | "zsh")),
            "fixture: expected a bare shell, got {command:?}");
    }

    fn rows(&self, listing: &Value) -> Vec<Value> {
        listing["leaders"].as_array().unwrap().iter().filter(|row| row["workspace"] == json!(self.ws)).cloned().collect()
    }

    #[track_caller]
    fn assert_listed(&self, why: &str) {
        let (json, human) = self.rig.listing();
        let rows = self.rows(&json);
        assert!(rows.len() == 1 && rows[0]["status"] == "LIVE" && human.contains(self.ws.to_str().unwrap()),
            "{why}: must be listed LIVE\n{json:#}\n{human}");
    }

    #[track_caller]
    fn assert_hidden(&self, why: &str) {
        let (json, human) = self.rig.listing();
        assert!(self.rows(&json).is_empty() && !human.contains(self.ws.to_str().unwrap()),
            "{why}: must not be in the default listing\nrows: {:#}\nhuman:\n{human}", json!(self.rows(&json)));
    }
}

// ── 1. Output size and guidance ──

fn many(rig: &Rig) -> Vec<Leader<'_>> {
    std::thread::scope(|scope| {
        let opened: Vec<_> = (0..MANY).map(|n| scope.spawn(move || {
            let leader = rig.pi(&format!("project-{n:02}"));
            leader.start("worker");
            leader
        })).collect();
        opened.into_iter().map(|handle| handle.join().unwrap()).collect()
    })
}

#[test]
fn many_leaders_are_all_listed_or_refused_with_a_way_to_narrow() {
    let rig = Rig::new("");
    let leaders = many(&rig);
    let human = rig.plain(&["leaders"]);
    assert!(human.len() <= LIMIT, "{} bytes", human.len());
    for leader in &leaders {
        assert!(human.lines().any(|line| line == leader.ws.to_str().unwrap()), "{} is missing:\n{human}", leader.ws.display());
    }
    let out = run(rig.command(env!("CARGO_BIN_EXE_team-agent")).current_dir(&rig.root).args(["leaders", "--json"]));
    let body = String::from_utf8(out.stdout).unwrap();
    assert_eq!(out.status.code(), Some(1), "{MANY} rows take {} bytes, which is refused", body.len());
    assert!(body.len() <= LIMIT && body.lines().count() == 1, "{body}");
    let refusal: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        (&refusal["ok"], &refusal["reason"], &refusal["match_count"], &refusal["counts"]),
        (&json!(false), &json!("output_too_large"), &json!(MANY), &json!({"LIVE": MANY})),
        "{refusal:#}"
    );
    assert!(refusal.get("leaders").is_none(), "no list at all, not an empty one: {refusal:#}");
    assert!(refusal["action"].as_str().unwrap().contains("--search"), "{refusal:#}");
    let found: Value = serde_json::from_str(&rig.plain(&["leaders", "--search", "project-17", "--json"])).unwrap();
    assert_eq!((leaders[17].rows(&found).len(), found["leaders"].as_array().unwrap().len()), (1, 1), "{found:#}");
}

#[test]
fn control_search_finds_one_leader_and_help_documents_it() {
    let rig = Rig::new("");
    let (alpha, beta) = (rig.pi("alpha"), rig.pi("beta"));
    alpha.start("worker");
    beta.start("worker");
    let found: Value = serde_json::from_str(&rig.plain(&["leaders", "--search", "ALPHA", "--json"])).unwrap();
    assert_eq!((alpha.rows(&found).len(), beta.rows(&found).len()), (1, 0), "{found:#}");
    assert!(rig.plain(&["leaders", "--help"]).contains("--search"));
}

// ── 2. The field report: Pi has exited, the pane is a shell ──

#[test]
fn hand_started_leader_back_at_bash_is_hidden() {
    let rig = Rig::new("");
    let leader = rig.pi("ws");
    leader.start("worker");
    leader.assert_listed("before Pi exits");
    leader.quit_pi();
    leader.assert_hidden("Pi exited and the pane is a bare bash");
}

/// The launcher marks its own pane when Pi ends, and the listing honours that mark.
#[test]
fn control_launched_leader_after_pi_exits_is_hidden() {
    let rig = Rig::new("exec");
    let leader = rig.open("ws", "env -u TMUX -u TMUX_PANE team-agent pi");
    let session = wait("the launcher's binding", || {
        let receiver = leader.state()["leader_receiver"].clone();
        (receiver["pane_id"] == json!(leader.pane)).then(|| receiver["session_name"].as_str().unwrap().to_owned())
    });
    // An attached launcher closes the pane itself when Pi ends; the field pane had been left detached.
    let clients = || rig.tmux(&leader.socket, &["list-clients"]).stdout;
    wait("the launcher to attach", || (!clients().is_empty()).then_some(()));
    assert!(rig.tmux(&leader.socket, &["detach-client", "-s", &session]).status.success());
    wait("the launcher to detach", || clients().is_empty().then_some(()));
    leader.start("worker");
    leader.assert_listed("before Pi exits");
    leader.quit_pi();
    leader.assert_hidden("Pi exited in a launched pane");
}

#[test]
fn control_leader_whose_pane_is_gone_is_hidden() {
    let rig = Rig::new("");
    let keep = rig.pi("other");
    keep.start("worker");
    let leader = rig.pi("ws");
    leader.start("worker");
    leader.assert_listed("before the pane closes");
    assert!(rig.tmux(&leader.socket, &["kill-pane", "-t", &leader.pane]).status.success());
    wait("the pane to close", || leader.pane_command().is_none().then_some(()));
    leader.assert_hidden("the leader pane is gone");
    keep.assert_listed("an unrelated active team");
}

// ── 3. Closed teams and closed members ──

#[test]
fn control_stopped_team_is_hidden() {
    let rig = Rig::new("");
    let leader = rig.pi("ws");
    leader.start("worker");
    leader.assert_listed("before stop");
    leader.ok(&["stop", "--json"]);
    leader.assert_hidden("the team was stopped");
}

#[test]
fn leader_whose_members_were_all_stopped_is_listed() {
    let rig = Rig::new("");
    let leader = rig.pi("ws");
    leader.start("one");
    leader.start("two");
    leader.stop("one");
    leader.assert_listed("one of two members still runs");
    leader.stop("two");
    leader.assert_listed("every member was stopped");
}

/// Closed without `stop`: the state file still says `running`.
#[test]
fn leader_whose_member_panes_are_all_gone_is_listed() {
    let rig = Rig::new("");
    let leader = rig.pi("ws");
    leader.start("worker");
    leader.assert_listed("before the member closes");
    let pane = leader.member("worker")["pane_id"].as_str().unwrap().to_owned();
    assert!(rig.tmux(leader.member_socket(), &["kill-pane", "-t", &pane]).status.success());
    wait("the member pane to close", || (!leader.member_pane("worker")).then_some(()));
    leader.assert_listed("the only member's pane is gone");
}

/// The shape a fix must not break: Pi is alive although tmux names the pane's program `bash`.
#[test]
fn control_active_leader_with_a_live_member_is_listed() {
    let rig = Rig::new("");
    let leader = rig.pi("ws");
    leader.start("worker");
    assert_eq!(leader.pane_command().as_deref(), Some("bash"), "fixture: Pi runs under its shell wrapper");
    leader.assert_listed("Pi runs and a member runs");
}

/// A leader that never had a member is LIVE.
#[test]
fn control_new_leader_without_members_is_listed() {
    let rig = Rig::new("");
    let leader = rig.pi("ws");
    leader.ok(&["claim-leader", "--json"]);
    assert!(leader.state()["agents"].as_object().is_none_or(|agents| agents.is_empty()), "{:#}", leader.state());
    leader.assert_listed("a new leader that has started no member yet");
}
