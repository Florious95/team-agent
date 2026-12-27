// r6-hermetic-static-guard: real-machine isolation. Every process starts from env_clear with a private HOME, PATH,
// TMPDIR and TMUX_TMPDIR under one owned root. The terminals run on a private TMUX socket below that root, and the
// workspace with its .team/runtime/state.json is a directory inside it. Dropping the root closes its tmux servers
// and removes it.
//! What a team restart and a teammate's start leave behind when they fail, through the real CLI.
//!
//! RC-1712: a restart closes every old pane before its last check. When that check fails it
//! closes the new panes too, so a restart that says it was refused has ended the whole team,
//! and the records still name the panes that are gone. Here a person has split a teammate's
//! window to look around, which is enough to fail the check.
//!
//! RC-1561: when a new teammate fails to start while another one joins, its entry stays in the
//! team's roster file although the team has no such member. A stopped team then cannot start:
//! `start` refuses, and `restart` answers with advice to run `start`.
//!
//! The leader and teammates are real processes in real tmux panes. Stand-ins play the provider
//! programs. The state file is only read, and no team-agent output is faked.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "support/hermetic.rs"]
mod terminal;

use serde_json::Value;
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_team-agent");
const TEAM: [&str; 2] = ["alpha", "beta"];

/// The provider: draws an idle prompt, then runs the commands queued for its pane.
const CLAUDE: &str = r##"#!/bin/sh
if [ "$1" = --version ]; then echo '2.1.322 (Claude Code)'; exit 0; fi
id="$TMUX_PANE"
if [ "$1" = --desk ]; then id="$2"; fi
rule=────────────────────────────────────────
printf 'Claude Code\n%s\n❯ \n%s\n' "$rule" "$rule"
: > "QUEUE/$id.up"
exec /usr/bin/perl -e '$0 = "claude"; my $q = $ARGV[0]; while (1) {
  system("/bin/sh", "$q.sh") if rename "$q.ready", "$q.sh";
  select undef, undef, undef, 0.05; }' "QUEUE/$id"
"##;

/// The native agy program, which a wrapper on PATH runs. It answers questions about itself.
/// Started as a teammate, it waits until told to go and then exits with an error, as a program
/// that cannot log in would.
#[cfg(target_os = "macos")]
const AGY: &str = r##"
#include <stdio.h>
#include <string.h>
#include <unistd.h>
int main(int argc, char **argv) {
    for (int i = 1; i < argc; i++) if (!strcmp(argv[i], "--version")) {
        usleep(400000); /* long enough to be seen running, as the real one is */
        return puts("1.5.22") < 0;
    }
    if (argc > 1 && !strcmp(argv[1], "models"))
        return puts("Fetching available models...\ngemini-helium-high\tGemini Helium (High)") < 0;
    if (!isatty(0)) return 0;
    fclose(fopen(QUEUE "/agy.up", "w"));
    for (int i = 0; i < 1200 && access(QUEUE "/agy.go", F_OK); i++) usleep(50000);
    puts("Error: not logged in");
    return 1;
}
"##;

fn start(name: &str) -> String {
    format!("start {name} --team crew --provider claude --model claude-haiku-5-5 --bypass true")
}

struct Desks {
    // Closes every tmux server below the root, then removes the root.
    _owned: terminal::proc_guard::TmuxRoot,
    root: PathBuf,
    ws: PathBuf,
}

struct Reply {
    code: i32,
    json: Value,
    text: String,
}

impl Reply {
    fn ok(self) -> Self {
        assert!(self.code == 0 && self.json["ok"] == true, "{}", self.text);
        self
    }
}

fn wait_for<T>(what: &str, mut probe: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(value) = probe() {
            return value;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

impl Desks {
    fn new() -> Self {
        let owned = terminal::proc_guard::TmuxRoot::new();
        let root = owned.path().canonicalize().unwrap();
        for dir in ["w", "home", "tt", "tmp", "bin", "q"] {
            fs::create_dir(root.join(dir)).unwrap();
        }
        let queue = root.join("q");
        let claude = root.join("bin/claude");
        fs::write(&claude, CLAUDE.replace("QUEUE", queue.to_str().unwrap())).unwrap();
        fs::set_permissions(&claude, fs::Permissions::from_mode(0o755)).unwrap();
        symlink(BIN, root.join("bin/team-agent")).unwrap();
        let desks = Self {
            _owned: owned,
            ws: root.join("w"),
            root,
        };
        let leader = "exec claude --desk leader";
        desks.tmux(
            &desks.root.join("s"),
            &["new-session", "-d", "-s", "desks", "-n", "leader", leader],
        );
        desks.wait_up("leader");
        for name in TEAM {
            desks.run(&start(name)).ok();
        }
        desks
    }

    /// Put agy on PATH.
    #[cfg(target_os = "macos")]
    fn install_agy(&self) {
        let source = self.root.join("agy.c");
        fs::write(&source, AGY).unwrap();
        let built = Command::new("cc")
            .arg(format!("-DQUEUE={:?}", self.root.join("q")))
            .arg("-o")
            .arg(self.root.join("antigravity"))
            .arg(&source)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&built.stderr);
        assert!(built.status.success(), "fixture: {stderr}");
        let agy = self.root.join("bin/agy");
        let native = self.root.join("antigravity");
        fs::write(
            &agy,
            format!("#!/bin/sh\nexec '{}' \"$@\"\n", native.display()),
        )
        .unwrap();
        fs::set_permissions(&agy, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn tmux(&self, socket: &Path, args: &[&str]) -> String {
        let program = terminal::fixture_tmux_binary();
        let bin = Path::new(&program).parent().unwrap().display();
        let path = format!("{}:{bin}:/usr/bin:/bin", self.root.join("bin").display());
        let output = Command::new(&program)
            .env_clear()
            .env("HOME", self.root.join("home"))
            .env("PATH", path)
            .env("SHELL", "/bin/sh")
            .env("LANG", "en_US.UTF-8")
            .env("TERM", "xterm-256color")
            .env("TMPDIR", self.root.join("tmp"))
            .env("TMUX_TMPDIR", self.root.join("tt"))
            .env("TEAM_AGENT_AGENDA_RUNTIME_DIR", self.root.join("agenda"))
            .current_dir(&self.ws)
            .args(["-u", "-f", "/dev/null", "-S"])
            .arg(socket)
            .args(args)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "tmux {args:?}: {stderr}");
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    fn wait_up(&self, who: &str) {
        let up = self.root.join("q").join(format!("{who}.up"));
        wait_for(who, || up.exists().then_some(()));
    }

    /// Run team-agent ARGS in the leader's terminal.
    fn run(&self, args: &str) -> Reply {
        self.shell(&format!("team-agent {args} --json"))
    }

    /// Run this command line in the leader's terminal.
    fn shell(&self, command: &str) -> Reply {
        let file = |ext: &str| self.root.join("q").join(format!("leader.{ext}"));
        let _ = fs::remove_file(file("code"));
        let q = self.root.join("q").join("leader");
        let q = q.display();
        let line = format!(
            "{{ {command}; }} > '{q}.out' 2> '{q}.err'\n\
             echo $? > '{q}.tmp'; mv '{q}.tmp' '{q}.code'\n"
        );
        fs::write(file("new"), line).unwrap();
        fs::rename(file("new"), file("ready")).unwrap();
        let code = wait_for(command, || fs::read_to_string(file("code")).ok());
        let stdout = fs::read_to_string(file("out")).unwrap();
        let stderr = fs::read_to_string(file("err")).unwrap();
        Reply {
            code: code.trim().parse().unwrap(),
            json: serde_json::from_str(&stdout).unwrap_or(Value::Null),
            text: format!("exit {}\n{stdout}{stderr}", code.trim()),
        }
    }

    fn crew(&self) -> Value {
        let state = fs::read(self.ws.join(".team/runtime/state.json")).unwrap();
        serde_json::from_slice::<Value>(&state).unwrap()["teams"]["crew"].clone()
    }

    fn crew_tmux(&self, args: &[&str]) -> String {
        self.tmux(
            Path::new(self.crew()["tmux_socket"].as_str().unwrap()),
            args,
        )
    }

    /// Split the window of this teammate, as a person does to look around; returns the new pane.
    fn split_window_of(&self, name: &str) -> String {
        let window = format!("={}:={name}", self.crew()["session_name"].as_str().unwrap());
        let format = "#{pane_id}";
        self.crew_tmux(&[
            "split-window",
            "-d",
            "-P",
            "-F",
            format,
            "-t",
            &window,
            "/bin/sh",
        ])
    }

    /// The process of each teammate, if its record names a pane that is really there.
    fn at_work(&self, team: &[&str]) -> Vec<Option<i64>> {
        let crew = self.crew();
        let panes = self.crew_tmux(&[
            "list-panes",
            "-a",
            "-F",
            "#{pane_id} #{pane_pid} #{pane_dead}",
        ]);
        team.iter()
            .map(|name| {
                let row = &crew["agents"][*name];
                let pid = row["pane_pid"].as_i64()?;
                let live = format!("{} {pid} 0", row["pane_id"].as_str()?);
                panes.lines().any(|pane| pane == live).then_some(pid)
            })
            .collect()
    }
}

/// A finished restart moved the team to new panes, and an unfinished one left it running:
/// either way every teammate is running where its record says.
fn assert_team_is_running(desks: &Desks, restart: &Reply) {
    let now = desks.at_work(&TEAM);
    assert!(
        now.iter().all(Option::is_some),
        "after the restart, {TEAM:?} run as {now:?} (None: the recorded pane is gone)\n\
         restart: {}\nsend to alpha: {}\nstatus: {}",
        restart.text,
        desks.run("send alpha hello --team crew").text,
        desks.run("status --team crew").text
    );
}

// ── RC-1712: what is left after a restart that cannot finish? ──

#[test]
fn a_restart_that_cannot_finish_does_not_end_the_team() {
    let desks = Desks::new();
    assert!(desks.at_work(&TEAM).iter().all(Option::is_some));
    desks.split_window_of("beta");
    let restart = desks.run("restart --team crew");
    assert_team_is_running(&desks, &restart);
}

#[test]
fn an_undisturbed_restart_replaces_every_teammate() {
    let desks = Desks::new();
    let before = desks.at_work(&TEAM);
    let restart = desks.run("restart --team crew").ok();
    assert_team_is_running(&desks, &restart);
    let after = desks.at_work(&TEAM);
    assert!(before.iter().zip(&after).all(|(old, new)| old != new));
}

#[test]
fn a_restart_after_the_extra_pane_is_closed_replaces_every_teammate() {
    let desks = Desks::new();
    let pane = desks.split_window_of("beta");
    desks.crew_tmux(&["kill-pane", "-t", &pane]);
    let restart = desks.run("restart --team crew").ok();
    assert_team_is_running(&desks, &restart);
}

// ── RC-1561: what is left after a teammate that never joined? ──

/// Stop the whole team, start it again, and expect these teammates back.
fn assert_team_comes_back(desks: &Desks, team: &[&str]) {
    assert!(desks.at_work(team).iter().all(Option::is_some));
    let status = desks.run("status --team crew").text;
    desks.run("stop --team crew").ok();
    let start = desks.run("start --team crew");
    assert!(
        start.code == 0 && desks.at_work(team).iter().all(Option::is_some),
        "{team:?} were running and the team stopped cleanly, but it does not start again\n\
         start: {}\nrestart: {}\nstatus before the stop: {status}",
        start.text,
        desks.run("restart --team crew").text
    );
}

/// The leader adds two teammates at once. One program exits while it starts, after the other
/// teammate has joined.
#[cfg(target_os = "macos")]
#[test]
fn a_teammate_that_never_joined_does_not_keep_the_team_from_starting() {
    let desks = Desks::new();
    desks.install_agy();
    let q = desks.root.join("q");
    let q = q.display();
    let late = "start late --team crew --provider agy --model gemini-helium-high --bypass true";
    let gamma = start("gamma");
    let added = desks.shell(&format!(
        "team-agent {late} --json & while [ ! -f '{q}/agy.up' ]; do sleep 0.05; done; \
         team-agent {gamma} --json > '{q}/gamma.out'; : > '{q}/agy.go'; wait $!"
    ));
    let joined = fs::read_to_string(desks.root.join("q/gamma.out")).unwrap();

    // Already promised and kept: the failed start says so, and leaves no member and no pane.
    assert_eq!(
        (added.code, &added.json["ok"]),
        (1, &false.into()),
        "{}",
        added.text
    );
    assert!(joined.contains("\"ok\":true"), "{joined}");
    let crew = desks.crew();
    assert!(crew["agents"].get("late").is_none(), "{}", crew["agents"]);
    println!("the failed start: {}", added.text);

    assert_team_comes_back(&desks, &["alpha", "beta", "gamma"]);
}

#[test]
fn a_team_that_a_teammate_joined_starts_again() {
    let desks = Desks::new();
    desks.run(&start("gamma")).ok();
    assert_team_comes_back(&desks, &["alpha", "beta", "gamma"]);
}

/// The same failure with nobody else joining takes the entry back.
#[cfg(target_os = "macos")]
#[test]
fn a_teammate_that_failed_alone_does_not_keep_the_team_from_starting() {
    let desks = Desks::new();
    desks.install_agy();
    fs::write(desks.root.join("q/agy.go"), "").unwrap();
    let late = "start late --team crew --provider agy --model gemini-helium-high --bypass true";
    let added = desks.run(late);
    assert_eq!(added.code, 1, "{}", added.text);
    assert!(desks.root.join("q/agy.up").exists(), "fixture: agy ran");
    assert_team_comes_back(&desks, &TEAM);
}
