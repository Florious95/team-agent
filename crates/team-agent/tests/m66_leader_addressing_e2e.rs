// r6-hermetic-static-guard: real-machine isolation. Every process starts from env_clear with a private
// HOME, TMUX_TMPDIR and TMPDIR under this test's own root; TMUX and TMUX_PANE only ever name that root's
// own tmux servers, and TEAM_AGENT_WORKSPACE is never inherited.
//! M66: a directory is enough to reach its only live leader. With several live leaders, 'team-agent leaders'
//! shows who is under whom and prints one command per leader, and a send that names only the directory is refused.
//!
//! Leaders and nested leaders are a scripted 'pi' in real tmux panes, bound by the real CLI. The script runs the
//! commands a test hands it, as Pi's tool shell would, and records what is typed into its pane. The person
//! looking at the list and sending is a plain shell outside tmux. Nothing edits a state or registry file.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use serde_json::{json, Value};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

const PI_JS: &str = r#"
process.title = 'pi';
const fs = require('node:fs'), path = require('node:path');
const { spawnSync } = require('node:child_process');
const dir = path.join(__dirname, 'pi', path.basename(process.env.TMUX.split(',')[0]) + process.env.TMUX_PANE);
const put = (name, value) => {
  fs.writeFileSync(path.join(dir, name + '.tmp'), JSON.stringify(value));
  fs.renameSync(path.join(dir, name + '.tmp'), path.join(dir, name));
};
fs.mkdirSync(dir, { recursive: true });
// Pi's editor as it looks on screen: the draft between two rules, then the status line. Enter clears the draft.
let draft = '';
const draw = () => {
  const rule = '─'.repeat(60);
  const rows = draft.replace(/\x1b\[20[01]~/g, '').split(/\r\n|\r|\n/).slice(-4).map((row) => row.slice(0, 150));
  process.stdout.write('\x1b[2J\x1b[H' + [rule, ...rows, rule, 'fake-model · max · 0%/272k · 0% · $0.00'].join('\r\n'));
};
process.stdin.setRawMode(true);
process.stdin.on('data', (bytes) => {
  fs.appendFileSync(path.join(dir, 'typed'), bytes);
  draft += bytes;
  const pasting = draft.lastIndexOf('\x1b[200~') > draft.lastIndexOf('\x1b[201~');
  if (!pasting && draft.endsWith('\r')) draft = '';
  draw();
});
process.on('exit', () => process.stdout.write('\x1b[2J\x1b[H'));
process.stdout.write('\x1b[?2004h');
draw();
put('ready', {});
setTimeout(() => process.exit(9), 600000);
setInterval(() => {
  const file = path.join(dir, 'request');
  if (!fs.existsSync(file)) return;
  const argv = JSON.parse(fs.readFileSync(file));
  fs.unlinkSync(file);
  if (!argv.length) process.exit(0);
  const run = spawnSync(path.join(__dirname, 'bin/team-agent'), argv, { encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'] });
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
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        if let Some(value) = probe() {
            return value;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn read(path: &Path) -> Option<Value> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

fn show(out: &Output) -> String {
    format!("exit {:?}\nstdout: {}\nstderr: {}", out.status.code(), String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr))
}

/// One workspace, its private tmux server for hand-opened terminals, and the outside shell.
struct Rig {
    root: PathBuf,
    ws: PathBuf,
    socket: PathBuf,
}

/// One pane running Pi.
struct Pi<'a> {
    rig: &'a Rig,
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
                        let _ = Command::new(which("tmux")).arg("-S").arg(entry.path()).arg("kill-server").output();
                    }
                    _ => {}
                }
            }
        }
        let _ = Command::new("pkill").args(["-KILL", "-f"]).arg(&self.root).output();
        for _ in 0..50 {
            if std::fs::remove_dir_all(&self.root).is_ok() || !self.root.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

impl Rig {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let raw = PathBuf::from("/tmp").join(format!("m66-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        // The space proves that a printed command is quoted.
        for dir in ["home", "bin", "tmp", "tt", "pi", "my project"] {
            std::fs::create_dir_all(raw.join(dir)).unwrap();
        }
        let root = raw.canonicalize().unwrap();
        std::fs::write(root.join("pi.js"), PI_JS).unwrap();
        let wrapper = root.join("bin/pi");
        std::fs::write(&wrapper, format!(
            "#!/bin/bash\ncase \"$1\" in\n--version) echo 1.6.0; exit;;\n--list-models) printf 'provider  model  context\\nfake  fake-model  1000\\n'; exit;;\nesac\nexec '{}' '{}' \"$@\"\n",
            which("node").display(), root.join("pi.js").display())).unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_team-agent"), root.join("bin/team-agent")).unwrap();
        Self { ws: root.join("my project"), socket: root.join("user.sock"), root }
    }

    fn command(&self, program: &str) -> Command {
        let mut command = Command::new(program);
        command.env_clear()
            .env("HOME", self.root.join("home"))
            .env("PATH", format!("{}:{}:/usr/bin:/bin:/usr/sbin:/sbin", self.root.join("bin").display(), which("tmux").parent().unwrap().display()))
            // The default view hides workspaces under the temp dir; this one counts as ordinary.
            .env("TMPDIR", self.root.join("tmp"))
            .env("TMUX_TMPDIR", self.root.join("tt"))
            .env("SHELL", "/bin/bash")
            .env("LANG", "en_US.UTF-8")
            .env("TERM", "xterm-256color")
            .env("USER", "tester")
            .current_dir(&self.root)
            .stdin(Stdio::null());
        command
    }

    fn tmux(&self, socket: &str, args: &[&str]) -> String {
        let out = self.command("tmux").args(["-f", "/dev/null", "-S", socket]).args(args).output().unwrap();
        assert!(out.status.success(), "fixture: tmux {args:?}: {}", show(&out));
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    /// 'team-agent' from the plain shell outside tmux and outside the workspace.
    fn outside(&self, args: &[&str]) -> Output {
        self.command(env!("CARGO_BIN_EXE_team-agent")).args(args).output().unwrap()
    }

    #[track_caller]
    fn text(&self, args: &[&str]) -> String {
        let out = self.outside(args);
        assert!(out.status.success(), "{args:?}: {}", show(&out));
        String::from_utf8(out.stdout).unwrap()
    }

    #[track_caller]
    fn json(&self, args: &[&str]) -> Value {
        serde_json::from_str(&self.text(args)).unwrap()
    }

    fn dir(&self) -> &str {
        self.ws.to_str().unwrap()
    }

    /// The user opens a terminal in the workspace and types 'pi'.
    fn pi(&self) -> Pi<'_> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let session = format!("term{}", NEXT.fetch_add(1, Ordering::Relaxed));
        let socket = self.socket.to_str().unwrap();
        let pane = self.tmux(socket, &["new-session", "-d", "-P", "-F", "#{pane_id}", "-s", &session, "-x", "200", "-y", "50",
            "-c", self.dir(), "exec bash --noprofile --norc -i"]);
        self.tmux(socket, &["send-keys", "-t", &pane, "pi", "Enter"]);
        self.at(socket, &pane)
    }

    fn at(&self, socket: &str, pane: &str) -> Pi<'_> {
        let pi = Pi { rig: self, socket: socket.into(), pane: pane.into() };
        wait("Pi to start", || pi.file("ready").exists().then_some(()));
        pi
    }

    fn state(&self) -> Value {
        read(&self.ws.join(".team/runtime/state.json")).unwrap()
    }

    /// The terminal of a member.
    fn seat(&self, team: &str, name: &str) -> (String, String) {
        wait("a running member", || {
            let team = self.state()["teams"][team].clone();
            let pane = team["agents"][name]["pane_id"].as_str()?.to_owned();
            (team["agents"][name]["status"] == "running").then_some(())?;
            Some((team["tmux_socket"].as_str()?.to_owned(), pane))
        })
    }

    fn mail(&self, team: &str) -> Vec<Value> {
        self.json(&["inbox", "leader", "-n", "50", "--workspace", self.dir(), "--team", team, "--json"])["messages"].as_array().unwrap().clone()
    }

    fn got(&self, team: &str, marker: &str) -> usize {
        self.mail(team).iter().filter(|row| row["content"] == marker).count()
    }

    fn listing(&self) -> String {
        self.text(&["leaders", "--workspace", self.dir()])
    }

    /// Every team with a live leader, and the row that lists it: a leader of several teams has one row with `team_keys`.
    fn live(&self) -> Vec<(String, Value)> {
        self.json(&["leaders", "--all", "--workspace", self.dir(), "--json"])["leaders"].as_array().unwrap().iter()
            .filter(|row| row["status"] == "LIVE")
            .flat_map(|row| {
                let teams = row["team_keys"].as_array().cloned().unwrap_or_else(|| vec![row["team_key"].clone()]);
                teams.into_iter().map(|team| (team.as_str().unwrap().to_owned(), row.clone()))
            }).collect()
    }

    fn wait_live(&self, teams: &[&str]) {
        let mut want: Vec<_> = teams.iter().map(|team| team.to_string()).collect();
        want.sort();
        wait(&format!("fixture: {want:?} to be the live registrations"), || {
            let mut now: Vec<_> = self.live().into_iter().map(|(team, _)| team).collect();
            now.sort();
            (now == want).then_some(())
        });
    }

    fn command_for(&self, team: &str) -> String {
        format!("team-agent send leader 'message' --workspace '{}' --team '{team}'", self.dir())
    }

    fn to_directory(&self, marker: &str, json: bool) -> Output {
        let mut args = vec!["send", "leader", marker, "--workspace", self.dir()];
        args.extend(json.then_some("--json"));
        self.outside(&args)
    }

    /// The default list is the directory and nothing else, and the directory is a working address.
    #[track_caller]
    fn assert_directory_reaches(&self, leader: &Pi, team: &str, marker: &str) {
        let out = self.to_directory(marker, true);
        assert_eq!(out.status.code(), Some(0), "the directory alone must reach its only live leader: {}", show(&out));
        let receipt: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert!(receipt["ok"] == true && receipt["status"] == "sent", "{receipt}");
        leader.wait_typed(marker);
        assert_eq!(self.got(team, marker), 1, "one stored copy in {team}: {:?}", self.mail(team));
        let list = self.listing();
        let shown: Vec<_> = list.lines().filter(|line| !line.is_empty() && !line.starts_with("hidden ")).collect();
        assert_eq!(shown, [self.dir()], "one live leader is shown as its directory only:\n{list}");
    }

    /// Directory-only sends are refused in both faces, and no mailbox or pane changes.
    /// 'rows' is each leader's team and depth, in display order.
    #[track_caller]
    fn assert_ambiguous(&self, rows: &[(&str, usize)], panes: &[&Pi]) {
        let before: Vec<_> = rows.iter().map(|(team, _)| self.mail(team)).collect();
        let count = rows.len().to_string();

        let out = self.to_directory("never-sent", true);
        assert_eq!(out.status.code(), Some(1), "{count} live leaders: {}", show(&out));
        let body: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert!(body["ok"] == false && body["reason"] == "name_ambiguous" && body["stored"] == false, "{body}");
        let state = self.state();
        let candidates: Vec<_> = body["candidates"].as_array().unwrap().iter()
            .map(|row| (row["team_key"].clone(), row["command"].clone(), row.get("parent_team_key").cloned())).collect();
        let want: Vec<_> = rows.iter().map(|(team, _)|
            (json!(team), json!(self.command_for(team)), state["teams"][*team].get("parent_team_key").cloned())).collect();
        assert_eq!(candidates, want, "{body}");

        let out = self.to_directory("never-sent", false);
        assert_eq!(out.status.code(), Some(1), "{}", show(&out));
        let human = show(&out);
        assert!(human.contains("Nothing was sent") && human.contains(self.dir()) && human.contains(&count), "{human}");
        self.assert_rows(&human, rows);

        let after: Vec<_> = rows.iter().map(|(team, _)| self.mail(team)).collect();
        assert_eq!(before, after, "a refused send stores nothing");
        for pane in panes {
            assert!(!pane.typed().contains("never-sent"), "a refused send types nothing");
        }
    }

    /// One line per leader, in order, two spaces deeper per level, ending in that leader's command.
    #[track_caller]
    fn assert_rows(&self, text: &str, rows: &[(&str, usize)]) {
        let found: Vec<_> = text.lines().filter(|line| line.contains("team-agent send leader")).map(|line| {
            let row = line.trim_start();
            let (team, command) = row.split_once("  ").unwrap_or((row, ""));
            (line.len() - row.len(), team.to_owned(), command.trim_start().to_owned())
        }).collect();
        let want: Vec<_> = rows.iter().map(|(team, depth)| (2 + 2 * depth, team.to_string(), self.command_for(team))).collect();
        assert_eq!(found, want, "{text}");
    }

    #[track_caller]
    fn assert_listed(&self, rows: &[(&str, usize)]) {
        let list = self.listing();
        assert_eq!(list.lines().next(), Some(format!("{} ({} live leaders)", self.dir(), rows.len()).as_str()), "{list}");
        self.assert_rows(&list, rows);
    }

    /// Copies each printed command into a shell, changing only the message, and checks who receives it.
    #[track_caller]
    fn assert_printed_commands_work(&self, leaders: &[(&str, &Pi)]) {
        let list = self.listing();
        for (team, pi) in leaders {
            let end = format!("--team '{team}'");
            let line = list.lines().find(|line| line.ends_with(&end)).unwrap_or_else(|| panic!("no command for {team}:\n{list}"));
            let marker = format!("copied-for-{team}");
            let command = line[line.find("team-agent send").unwrap()..].replacen("'message'", &format!("'{marker}'"), 1);
            let out = self.command("/bin/sh").args(["-c", &command]).output().unwrap();
            assert!(out.status.success(), "{command}: {}", show(&out));
            pi.wait_typed(&marker);
            for (other, pane) in leaders {
                let mine = usize::from(other == team);
                assert_eq!(self.got(other, &marker), mine, "{command}: mailbox of {other}");
                assert_eq!(pane.typed().contains(&marker), mine == 1, "{command}: pane of {other}");
            }
        }
    }
}

impl Pi<'_> {
    fn file(&self, name: &str) -> PathBuf {
        let socket = Path::new(&self.socket).file_name().unwrap().to_str().unwrap();
        self.rig.root.join("pi").join(format!("{socket}{}", self.pane)).join(name)
    }

    fn request(&self, argv: &[&str]) {
        std::fs::write(self.file("next"), json!(argv).to_string()).unwrap();
        std::fs::rename(self.file("next"), self.file("request")).unwrap();
    }

    /// Runs a command from inside this Pi and requires success.
    #[track_caller]
    fn ok(&self, argv: &[&str]) -> Value {
        let _ = std::fs::remove_file(self.file("reply"));
        self.request(argv);
        let done = wait(&format!("fixture: {argv:?}"), || read(&self.file("reply")));
        assert_eq!(done["code"], 0, "fixture: {argv:?}: {done:#}");
        serde_json::from_str(done["stdout"].as_str().unwrap()).unwrap()
    }

    /// Starts a scripted member that never leads.
    #[track_caller]
    fn start(&self, team: &str, name: &str) {
        self.ok(&["start", name, "--team", team, "--provider", "fake", "--model", "fake", "--bypass", "false", "--json"]);
        self.rig.seat(team, name);
    }

    /// Starts a member that is itself a Pi, and so can lead a team of its own.
    #[track_caller]
    fn start_pi(&self, team: &str, name: &str) -> Pi<'_> {
        self.ok(&["start", name, "--team", team, "--provider", "pi", "--model", "fake/fake-model", "--bypass", "false", "--json"]);
        let (socket, pane) = self.rig.seat(team, name);
        self.rig.at(&socket, &pane)
    }

    fn typed(&self) -> String {
        String::from_utf8_lossy(&std::fs::read(self.file("typed")).unwrap_or_default()).into_owned()
    }

    #[track_caller]
    fn wait_typed(&self, marker: &str) {
        wait(&format!("{marker:?} to be typed into the leader pane"), || self.typed().contains(marker).then_some(()));
    }

    /// Pi exits. A hand-opened pane stays, back at bash.
    fn quit(&self) {
        self.request(&[]);
    }
}

// ── 1. One live leader: its directory is the whole address ──

#[test]
fn a_leader_without_members_is_its_directory() {
    let rig = Rig::new();
    let leader = rig.pi();
    leader.ok(&["claim-leader", "--json"]);
    let live = rig.live();
    assert_eq!(live.len(), 1, "fixture: {live:?}");
    rig.assert_directory_reaches(&leader, &live[0].0, "no-members");
}

#[test]
fn a_leader_whose_members_are_all_closed_is_still_its_directory() {
    let rig = Rig::new();
    let leader = rig.pi();
    leader.start("alpha", "one");
    leader.start("alpha", "two");
    rig.assert_directory_reaches(&leader, "alpha", "members-running");
    leader.ok(&["stop", "one", "--team", "alpha", "--json"]);
    // Closed without 'stop': the state file still says running.
    let (socket, pane) = rig.seat("alpha", "two");
    rig.tmux(&socket, &["kill-pane", "-t", &pane]);
    rig.assert_directory_reaches(&leader, "alpha", "one-stopped-one-closed");
    leader.ok(&["stop", "two", "--team", "alpha", "--json"]);
    rig.assert_directory_reaches(&leader, "alpha", "all-stopped");
}

/// A stopped team and a team whose leader has exited do not make the only live leader ambiguous.
#[test]
fn dead_teams_beside_the_only_live_leader_do_not_matter() {
    let rig = Rig::new();
    let leader = rig.pi();
    leader.start("stopped", "worker");
    leader.ok(&["stop", "--team", "stopped", "--json"]);
    leader.start("works", "worker");
    let gone = rig.pi();
    gone.start("left", "worker");
    rig.wait_live(&["left", "works"]);
    gone.quit();
    rig.wait_live(&["works"]);
    rig.assert_directory_reaches(&leader, "works", "only-one-is-alive");
    for team in ["stopped", "left"] {
        assert_eq!(rig.got(team, "only-one-is-alive"), 0, "{team} receives nothing");
    }
}

/// Two teams led by one conversation are one leader.
#[test]
fn one_leader_of_two_teams_is_one_directory() {
    let rig = Rig::new();
    let leader = rig.pi();
    leader.start("alpha", "worker");
    leader.start("beta", "worker");
    rig.wait_live(&["alpha", "beta"]);
    let out = rig.to_directory("one-conversation", true);
    assert_eq!(out.status.code(), Some(0), "one leader is not ambiguous: {}", show(&out));
    leader.wait_typed("one-conversation");
    assert_eq!(rig.got("alpha", "one-conversation") + rig.got("beta", "one-conversation"), 1, "stored once");
    let list = rig.listing();
    assert_eq!(list.trim_end(), rig.dir(), "{list}");
}

// ── 2. Several live leaders: choose one from the printed commands ──

#[test]
fn sibling_leaders_are_refused_by_directory_and_reached_by_the_printed_commands() {
    let rig = Rig::new();
    let (one, two) = (rig.pi(), rig.pi());
    two.start("beta", "worker");
    one.start("alpha", "worker");
    rig.wait_live(&["alpha", "beta"]);
    let rows = [("alpha", 0), ("beta", 0)];
    rig.assert_ambiguous(&rows, &[&one, &two]);
    rig.assert_listed(&rows);
    rig.assert_printed_commands_work(&[("alpha", &one), ("beta", &two)]);

    // Once one of them leaves, the directory is enough again.
    two.quit();
    rig.wait_live(&["alpha"]);
    rig.assert_directory_reaches(&one, "alpha", "alone-again");
}

/// zeta leads beta's leader, who leads alpha's leader; omega is unrelated. Sorting by name would put
/// every one of them in the wrong place.
#[test]
fn nested_leaders_are_shown_under_their_parent_and_each_command_works() {
    let rig = Rig::new();
    let (top, other) = (rig.pi(), rig.pi());
    let middle = top.start_pi("zeta", "middle");
    let bottom = middle.start_pi("beta", "bottom");
    bottom.start("alpha", "worker");
    other.start("omega", "worker");
    rig.wait_live(&["alpha", "beta", "omega", "zeta"]);

    let rows = [("omega", 0), ("zeta", 0), ("beta", 1), ("alpha", 2)];
    rig.assert_ambiguous(&rows, &[&top, &middle, &bottom, &other]);
    rig.assert_listed(&rows);
    let parents: Vec<_> = rig.live().into_iter().map(|(team, row)| (team, row.get("parent_team_key").cloned())).collect();
    for (team, parent) in [("omega", None), ("zeta", None), ("beta", Some(json!("zeta"))), ("alpha", Some(json!("beta")))] {
        assert!(parents.contains(&(team.into(), parent)), "{team}: {parents:?}");
    }
    rig.assert_printed_commands_work(&[("omega", &other), ("zeta", &top), ("beta", &middle), ("alpha", &bottom)]);

    // A search that finds one nested leader still says there are others and whom it is under.
    let found = rig.text(&["leaders", "--workspace", rig.dir(), "--search", "alpha"]);
    let lines: Vec<_> = found.trim_end().lines().collect();
    assert_eq!(lines.len(), 2, "{found}");
    assert_eq!(lines[0], format!("{} (4 live leaders)", rig.dir()), "{found}");
    assert!(lines[1].starts_with("  alpha") && lines[1].contains("(under beta)") && lines[1].ends_with(&rig.command_for("alpha")), "{found}");

    // With the middle leader gone, the bottom one moves up to the nearest live leader.
    middle.quit();
    rig.wait_live(&["alpha", "omega", "zeta"]);
    let rows = [("omega", 0), ("zeta", 0), ("alpha", 1)];
    rig.assert_ambiguous(&rows, &[&top, &bottom, &other]);
    rig.assert_listed(&rows);
}

// ── 3. What must not change ──

#[test]
fn control_a_named_team_is_reached_beside_other_live_leaders() {
    let rig = Rig::new();
    let (one, two) = (rig.pi(), rig.pi());
    one.start("alpha", "worker");
    two.start("beta", "worker");
    rig.wait_live(&["alpha", "beta"]);
    rig.text(&["send", "leader", "by-flags", "--workspace", rig.dir(), "--team", "alpha"]);
    one.wait_typed("by-flags");
    rig.text(&["send", &format!("{}::beta/leader", rig.dir()), "by-address"]);
    two.wait_typed("by-address");
    assert_eq!(["by-flags", "by-address"].map(|marker| (rig.got("alpha", marker), rig.got("beta", marker))), [(1, 0), (0, 1)]);
}

/// A member that also leads a team keeps writing to its own leader when it names no team.
#[test]
fn control_a_member_still_writes_to_its_own_leader() {
    let rig = Rig::new();
    let top = rig.pi();
    let middle = top.start_pi("zeta", "middle");
    let bottom = middle.start_pi("beta", "bottom");
    rig.wait_live(&["beta", "zeta"]);
    middle.ok(&["send", "leader", "from-middle", "--json"]);
    top.wait_typed("from-middle");
    bottom.ok(&["send", "leader", "from-bottom", "--json"]);
    middle.wait_typed("from-bottom");
    assert_eq!(["from-middle", "from-bottom"].map(|marker| (rig.got("zeta", marker), rig.got("beta", marker))), [(1, 0), (0, 1)]);
}

/// No live leader: the only team's mailbox still takes the message, and nothing is typed into the bare shell.
#[test]
fn control_the_only_team_stores_mail_after_its_leader_left() {
    let rig = Rig::new();
    let leader = rig.pi();
    leader.start("alpha", "worker");
    rig.wait_live(&["alpha"]);
    leader.quit();
    rig.wait_live(&[]);
    let out = rig.to_directory("for-later", true);
    assert_eq!(out.status.code(), Some(0), "{}", show(&out));
    let receipt: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(receipt["ok"] == true && receipt["status"] == "stored", "{receipt}");
    assert_eq!(rig.got("alpha", "for-later"), 1);
    let screen = rig.tmux(&leader.socket, &["capture-pane", "-p", "-t", &leader.pane]);
    assert!(!screen.contains("for-later"), "{screen}");
}
