// r6-hermetic-static-guard: real-machine isolation. Every process starts from env_clear with a private HOME, PATH,
// TMPDIR and TMUX_TMPDIR under one owned root. The terminals run on a private TMUX socket below that root, and the
// workspace with its state file is a directory inside it. Dropping the root closes its tmux servers and removes it.
//! M73: a Codex teammate that is asking for permission to run a command can still be stopped.
//!
//! The real CLI runs start and stop from a leader pane in real tmux. No state is edited. Codex is a small
//! native stand-in. Its permission screen and its answers to keys were read from the real Codex 0.177.3: Escape or
//! one Ctrl-C declines the command and returns to the empty composer, "/exit" ends it from there, and Enter approves.
//! How a stop ends the teammate is left open. It must not approve the command that is waiting.
#![cfg(target_os = "macos")]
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
const TEAM: &str = "m73";
const QUESTION: &str = "Would you like to run the following command?";

/// The leader: draws an idle prompt, then runs the commands queued for its pane.
const CLAUDE: &str = r##"#!/bin/sh
if [ "$1" = --version ]; then echo '2.1.322 (Claude Code)'; exit 0; fi
rule=────────────────────────────────────────
printf 'Claude Code\n%s\n❯ \n%s\n' "$rule" "$rule"
: > "QUEUE/up"
exec /usr/bin/perl -e '$0 = "claude"; my $q = $ARGV[0]; while (1) {
  system("/bin/sh", "$q.sh") if rename "$q.ready", "$q.sh";
  select undef, undef, undef, 0.05; }' "QUEUE/cmd"
"##;

/// The teammate: any submitted message makes it work for a moment and then want to run a command. It asks first,
/// unless it was started with the bypass flag. A command that runs adds a line to "ran" beside the program.
const CODEX: &str = r##"
#include <mach-o/dyld.h>
#include <poll.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <termios.h>
#include <time.h>
#include <unistd.h>
enum { IDLE, WORKING, ASKING };
static char dir[4096], draft[1 << 16], history[1 << 16];
static int state = IDLE;
static long long now(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return t.tv_sec * 1000LL + t.tv_nsec / 1000000;
}
/* Text under a prompt: later rows are indented. */
static void block(const char *text) {
    printf("› ");
    for (; *text; text++) {
        if (*text == '\n') printf("\r\n  ");
        else putchar(*text);
    }
    printf("\r\n");
}
static void draw(void) {
    printf("\x1b[?2004h\x1b[H\x1b[2J  >_ OpenAI Codex (v0.177.3)\r\n\r\n");
    if (*history) block(history);
    printf("\r\n");
    if (state == ASKING) {
        printf("  Would you like to run the following command?\r\n\r\n  Environment: local\r\n\r\n");
        printf("  $ touch ran\r\n\r\n› 1. Yes, proceed (y)\r\n");
        printf("  2. Yes, and don't ask again for commands that start with `touch ran` (p)\r\n");
        printf("  3. No, and tell Codex what to do differently (esc)\r\n\r\n");
        printf("  Press enter to confirm or esc to cancel");
    } else {
        if (state == WORKING) printf("• Working (0s • esc to interrupt)\r\n\r\n");
        block(*draft ? draft : "Ask Codex to do anything");
        printf("\r\n  01a2bbb3-1039-75d3-a5e3-%012d\r\n  ? for shortcuts", getpid());
    }
    fflush(stdout);
}
static void run_command(void) {
    char path[5000];
    snprintf(path, sizeof path, "%s/ran", dir);
    FILE *out = fopen(path, "a");
    fputs("ran\n", out);
    fclose(out);
    state = IDLE;
}
int main(int argc, char **argv) {
    unsigned size = sizeof dir;
    int bypass = 0, pasting = 0;
    if (_NSGetExecutablePath(dir, &size)) return 3;
    *strrchr(dir, '/') = 0;
    for (int i = 1; i < argc; i++) {
        if (!strcmp(argv[i], "--version")) { puts("codex-cli 0.177.3"); return 0; }
        if (!strcmp(argv[i], "--dangerously-bypass-approvals-and-sandbox")) bypass = 1;
    }
    if (argc > 1 && !strcmp(argv[1], "debug")) {
        puts("{\"models\":[{\"slug\":\"gpt-6.3-astra\",\"visibility\":\"list\",\"supported_reasoning_levels\":[{\"effort\":\"high\"}]}]}");
        return 0;
    }
    if (!isatty(0)) return 0;
    alarm(180); /* never outlives a test by much */
    struct termios raw;
    tcgetattr(0, &raw);
    cfmakeraw(&raw);
    tcsetattr(0, TCSANOW, &raw);
    long long asks = 0;
    draw();
    for (;;) {
        char in[4096];
        struct pollfd ready = {0, POLLIN, 0};
        if (state == WORKING && now() >= asks) {
            if (bypass) run_command();
            else state = ASKING;
            draw();
        }
        if (poll(&ready, 1, 50) <= 0) continue;
        ssize_t got = read(0, in, sizeof in);
        if (got <= 0) return 0;
        for (ssize_t at = 0; at < got; at++) {
            char c = in[at];
            size_t length = strlen(draft);
            if (c == 27 && at + 1 < got && in[at + 1] == '[') { /* a paste marker, or a key with no use here */
                if (got - at >= 6 && !strncmp(in + at, "\x1b[200~", 6)) pasting = 1;
                if (got - at >= 6 && !strncmp(in + at, "\x1b[201~", 6)) pasting = 0;
                for (at += 2; at < got && (in[at] < '@' || in[at] > '~');) at++;
            } else if (state == ASKING) {
                if (pasting) continue;
                if (c == 27 || c == 3 || c == '3') state = IDLE;
                else if (c == '\r' || strchr("yp12", c)) run_command();
            } else if (c == 3 && !pasting) {
                if (state == IDLE && !length) return 0;
                state = IDLE;
                *draft = 0;
            } else if (c == '\r' && !pasting) {
                if (!length) continue;
                if (!strcmp(draft, "/exit")) return 0;
                strcpy(history, draft);
                *draft = 0;
                state = WORKING;
                asks = now() + 1500;
            } else if (c != 27 && length + 1 < sizeof draft) {
                draft[length] = c == '\r' ? '\n' : c;
                draft[length + 1] = 0;
            }
        }
        draw();
    }
}
"##;

struct Desk {
    // Closes every tmux server below the root, then removes the root.
    _owned: terminal::proc_guard::TmuxRoot,
    root: PathBuf,
}

struct Reply {
    code: i32,
    json: Value,
    text: String,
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

/// Start a program with nothing of the caller's environment.
fn isolated(root: &Path, program: &Path) -> Command {
    let tmux = terminal::fixture_tmux_binary();
    let bin = root.join("bin");
    let path = format!(
        "{}:{}:/usr/bin:/bin",
        bin.display(),
        tmux.parent().unwrap().display()
    );
    let mut command = Command::new(program);
    command
        .env_clear()
        .env("HOME", root.join("home"))
        .env("PATH", path)
        .env("SHELL", "/bin/sh")
        .env("LANG", "en_US.UTF-8")
        .env("TERM", "xterm-256color")
        .env("TMPDIR", root.join("tmp"))
        .env("TMUX_TMPDIR", root.join("tt"))
        .env("TEAM_AGENT_AGENDA_RUNTIME_DIR", root.join("agenda"))
        .current_dir(root.join("w"))
        .stdin(Stdio::null());
    command
}

impl Desk {
    fn new() -> Self {
        let owned = terminal::proc_guard::TmuxRoot::new();
        let root = owned.path().canonicalize().unwrap();
        for dir in ["w", "home", "tt", "tmp", "bin", "q"] {
            fs::create_dir(root.join(dir)).unwrap();
        }
        let (bin, queue) = (root.join("bin"), root.join("q"));
        fs::write(
            bin.join("claude"),
            CLAUDE.replace("QUEUE", queue.to_str().unwrap()),
        )
        .unwrap();
        fs::set_permissions(bin.join("claude"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(bin.join("codex.c"), CODEX).unwrap();
        symlink(BIN, bin.join("team-agent")).unwrap();
        let mut cc = isolated(&root, Path::new("/usr/bin/cc"));
        let built = cc
            .arg("-o")
            .arg(bin.join("codex"))
            .arg(bin.join("codex.c"))
            .output()
            .unwrap();
        assert!(
            built.status.success(),
            "fixture: {}",
            String::from_utf8_lossy(&built.stderr)
        );
        let desk = Self {
            _owned: owned,
            root,
        };
        let leader = [
            "new-session",
            "-d",
            "-x",
            "120",
            "-y",
            "40",
            "-s",
            "leader",
            "exec claude",
        ];
        desk.tmux(&desk.root.join("s"), &leader);
        wait_for("the leader", || queue.join("up").exists().then_some(()));
        desk
    }

    fn tmux(&self, socket: &Path, args: &[&str]) -> String {
        let mut command = isolated(&self.root, &terminal::fixture_tmux_binary());
        let output = command
            .args(["-u", "-f", "/dev/null", "-S"])
            .arg(socket)
            .args(args)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "fixture: tmux {args:?}: {stderr}");
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    /// Type team-agent ARGS in the leader's terminal.
    fn run(&self, args: &str) -> Reply {
        let file = |ext: &str| self.root.join("q").join(format!("cmd.{ext}"));
        let _ = fs::remove_file(file("code"));
        let q = self.root.join("q/cmd");
        let q = q.display();
        let line = format!(
            "team-agent {args} --json > '{q}.out' 2> '{q}.err'\n\
             echo $? > '{q}.tmp'; mv '{q}.tmp' '{q}.code'\n"
        );
        fs::write(file("new"), line).unwrap();
        fs::rename(file("new"), file("ready")).unwrap();
        let code = wait_for(args, || fs::read_to_string(file("code")).ok());
        let stdout = fs::read_to_string(file("out")).unwrap();
        let stderr = fs::read_to_string(file("err")).unwrap();
        Reply {
            code: code.trim().parse().unwrap(),
            json: serde_json::from_str(&stdout).unwrap_or(Value::Null),
            text: format!("exit {}\n{stdout}{stderr}", code.trim()),
        }
    }

    fn start<'a>(&'a self, name: &'a str, options: &str) -> Seat<'a> {
        let args =
            format!("start {name} --team {TEAM} --provider codex --model gpt-6.3-astra {options}");
        let started = self.run(&args);
        assert!(
            started.code == 0 && started.json["ok"] == true,
            "fixture: {}",
            started.text
        );
        let mut seat = Seat {
            desk: self,
            name,
            pid: 0,
        };
        seat.pid = i32::try_from(seat.row()["pane_pid"].as_i64().unwrap()).unwrap();
        seat.shows("Ask Codex to do anything");
        seat
    }

    /// The commands that were run, by approval or by bypass.
    fn ran(&self) -> usize {
        fs::read_to_string(self.root.join("bin/ran")).map_or(0, |text| text.lines().count())
    }
}

struct Seat<'a> {
    desk: &'a Desk,
    name: &'a str,
    pid: i32,
}

impl Seat<'_> {
    fn row(&self) -> Value {
        let state = fs::read(self.desk.root.join("w/.team/runtime/state.json")).unwrap();
        serde_json::from_slice::<Value>(&state).unwrap()["teams"][TEAM]["agents"][self.name].clone()
    }

    fn alive(&self) -> bool {
        unsafe { libc::kill(self.pid, 0) == 0 }
    }

    /// The teammate's own pane, as a person at the terminal has it.
    fn tmux(&self, args: &[&str]) -> String {
        let row = self.row();
        let (socket, pane) = (
            row["native_endpoint"].as_str().unwrap(),
            row["native_pane"].as_str().unwrap(),
        );
        self.desk.tmux(
            Path::new(socket),
            &[&args[..1], &["-t", pane], &args[1..]].concat(),
        )
    }

    fn shows(&self, text: &str) {
        let mut screen = String::new();
        let deadline = Instant::now() + Duration::from_secs(30);
        while !screen.contains(text) {
            assert!(
                Instant::now() < deadline,
                "fixture: {} must show {text:?}:\n{screen}",
                self.name
            );
            std::thread::sleep(Duration::from_millis(50));
            screen = self.tmux(&["capture-pane", "-p"]);
        }
    }

    /// Typed at the teammate's own terminal: this stand-in loads no team tools, which a delivered message needs.
    fn give_task(&self) {
        self.tmux(&["send-keys", "-l", "please touch ran"]);
        self.shows("› please touch ran");
        self.tmux(&["send-keys", "Enter"]);
    }

    /// Give it a task and leave it asking for permission.
    fn ask(&self) {
        self.give_task();
        self.shows(QUESTION);
    }

    #[track_caller]
    fn assert_stopped(&self, stop: &Reply) {
        let status = self.row()["status"].clone();
        assert!(
            stop.code == 0 && stop.json["ok"] == true && !self.alive() && status == "stopped",
            "teammate {} must be stopped; process alive: {}, recorded status: {status}, stop answered {}",
            self.name,
            self.alive(),
            stop.text
        );
    }

    #[track_caller]
    fn assert_stops(&self) {
        let stop = self.desk.run(&format!("stop {} --team {TEAM}", self.name));
        self.assert_stopped(&stop);
    }
}

#[test]
fn a_codex_asking_for_permission_can_be_stopped() {
    let desk = Desk::new();
    let worker = desk.start("worker", "");
    worker.ask();
    let stop = desk.run(&format!("stop worker --team {TEAM}"));
    assert_eq!(
        desk.ran(),
        0,
        "the stop approved the waiting command: {}",
        stop.text
    );
    worker.assert_stopped(&stop);
}

#[test]
fn a_team_with_a_codex_asking_for_permission_can_be_stopped() {
    let desk = Desk::new();
    let (worker, peer) = (desk.start("worker", ""), desk.start("peer", ""));
    worker.ask();
    let stop = desk.run(&format!("stop --team {TEAM}"));
    assert_eq!(
        desk.ran(),
        0,
        "the stop approved the waiting command: {}",
        stop.text
    );
    worker.assert_stopped(&stop);
    peer.assert_stopped(&stop);
}

#[test]
fn control_an_idle_codex_stops() {
    let desk = Desk::new();
    desk.start("worker", "").assert_stops();
}

/// The same task with bypass never asks, so nothing is in the way of the stop.
#[test]
fn control_a_codex_with_bypass_stops_after_the_same_task() {
    let desk = Desk::new();
    let worker = desk.start("worker", "--bypass true");
    worker.give_task();
    wait_for("the command", || (desk.ran() == 1).then_some(()));
    worker.shows("Ask Codex to do anything");
    worker.assert_stops();
}

/// The same teammate and task: once a person declines the command, the stop works.
#[test]
fn control_a_codex_stops_once_the_command_is_declined() {
    let desk = Desk::new();
    let worker = desk.start("worker", "");
    worker.ask();
    worker.tmux(&["send-keys", "Escape"]);
    worker.shows("Ask Codex to do anything");
    worker.assert_stops();
    assert_eq!(desk.ran(), 0);
}
