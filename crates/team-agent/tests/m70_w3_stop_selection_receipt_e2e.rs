// r6-hermetic-static-guard: real-machine isolation. Every process starts from env_clear with a private HOME, PATH,
// TMPDIR and TMUX_TMPDIR under one owned root. The terminals run on a private TMUX socket below that root, and the
// workspace is a directory inside it. Dropping the root closes its tmux servers and removes it.
//! What a person at a terminal gets from a team-wide stop, through the real CLI.
//!
//! RC-4747: with several teams alive, a stop that names none must not choose one.
//! RC-0171: a family stop that fails partway must name the sub-teams it already stopped.
//!
//! Leaders and teammates are real processes in real tmux panes. A stand-in for the claude
//! program runs each command from its own pane. No state is edited and no output is faked.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "support/hermetic.rs"]
mod terminal;

use serde_json::{json, Value};
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_team-agent");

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

/// An ordinary shell window that does the same, without any provider.
const SHELL: &str = r##"#!/bin/sh
q="QUEUE/$1"
: > "$q.up"
while :; do
  if [ -f "$q.ready" ]; then mv "$q.ready" "$q.sh"; /bin/sh "$q.sh"; fi
  sleep 0.05
done
"##;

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
        for (name, script) in [("claude", CLAUDE), ("desk", SHELL)] {
            let path = root.join("bin").join(name);
            fs::write(&path, script.replace("QUEUE", queue.to_str().unwrap())).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        symlink(BIN, root.join("bin/team-agent")).unwrap();
        let desks = Self {
            _owned: owned,
            ws: root.join("w"),
            root,
        };
        let home = "exec desk home";
        desks.tmux(
            &desks.socket(),
            &["new-session", "-d", "-s", "desks", "-n", "home", home],
        );
        desks.wait_up("home");
        desks
    }

    fn socket(&self) -> PathBuf {
        self.root.join("s")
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

    /// Open a terminal window in the workspace; it answers to its name.
    fn open(&self, name: &str, program: &str) {
        let args = ["new-window", "-d", "-t", "desks:", "-n", name, program];
        self.tmux(&self.socket(), &args);
        self.wait_up(name);
    }

    fn leader(&self, name: &str) {
        self.open(name, &format!("exec claude --desk {name}"));
    }

    fn close(&self, name: &str) {
        let window = format!("desks:={name}");
        self.tmux(&self.socket(), &["kill-window", "-t", &window]);
    }

    /// Type team-agent ARGS in the terminal of who.
    fn run(&self, who: &str, args: &str) -> Reply {
        let file = |ext: &str| self.root.join("q").join(format!("{who}.{ext}"));
        let _ = fs::remove_file(file("code"));
        let q = self.root.join("q").join(who);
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

    /// Start a team of one from the terminal of who; returns the teammate.
    fn start(&self, who: &str, team: &str) -> Seat {
        let args = format!(
            "start worker --team {team} --provider claude --model claude-haiku-5-5 --bypass true"
        );
        self.run(who, &args).ok();
        let row = &self.team(team)["agents"]["worker"];
        let seat = Seat {
            pane: row["pane_id"].as_str().unwrap().to_owned(),
            pid: i32::try_from(row["pane_pid"].as_i64().unwrap()).unwrap(),
        };
        self.wait_up(&seat.pane);
        seat
    }

    fn team(&self, team: &str) -> Value {
        let state = fs::read(self.ws.join(".team/runtime/state.json")).unwrap();
        serde_json::from_slice::<Value>(&state).unwrap()["teams"][team].clone()
    }
}

struct Seat {
    pane: String,
    pid: i32,
}

impl Seat {
    fn alive(&self) -> bool {
        unsafe { libc::kill(self.pid, 0) == 0 }
    }
}

// ── RC-4747: which team does a stop without --team act on? ──

/// Two teams of two leaders. The newer one is the active team on record.
fn two_teams() -> (Desks, Seat, Seat) {
    let desks = Desks::new();
    desks.leader("one");
    desks.leader("two");
    let older = desks.start("one", "older");
    let newer = desks.start("two", "newer");
    (desks, older, newer)
}

fn assert_plain_stop_chooses_no_team(desks: &Desks, who: &str, older: &Seat, newer: &Seat) {
    let before = [desks.team("older"), desks.team("newer")];
    let stop = desks.run(who, "stop");
    let unchanged = before == [desks.team("older"), desks.team("newer")];
    let lists_both = ["multiple alive teams", "older", "newer"]
        .iter()
        .all(|part| stop.text.contains(part));
    assert!(
        older.alive() && newer.alive() && unchanged && stop.code == 2 && lists_both,
        "two teams were alive and the stop named none, so it must stop nothing, exit 2 \
         and list both; team older alive: {}, team newer alive: {}, records unchanged: \
         {unchanged}\n{}",
        older.alive(),
        newer.alive(),
        stop.text
    );
}

#[test]
fn a_reopened_terminal_must_name_the_team_it_stops() {
    let (desks, older, newer) = two_teams();
    desks.close("one");
    desks.close("two");
    // The leader of the older team is back in a new window.
    desks.leader("again");
    assert_plain_stop_chooses_no_team(&desks, "again", &older, &newer);
}

#[test]
fn another_terminal_must_name_the_team_it_stops() {
    let (desks, older, newer) = two_teams();
    desks.close("two");
    assert_plain_stop_chooses_no_team(&desks, "home", &older, &newer);
}

#[test]
fn a_plain_stop_never_touches_teams_whose_leaders_are_present() {
    let (desks, older, newer) = two_teams();
    let stop = desks.run("home", "stop");
    assert!(stop.code != 0 && stop.json["ok"] != true, "{}", stop.text);
    assert!(older.alive() && newer.alive(), "{}", stop.text);
}

#[test]
fn a_leader_stops_its_own_team_without_naming_it() {
    let (desks, older, newer) = two_teams();
    let stop = desks.run("one", "stop").ok();
    assert_eq!(stop.json["scope"]["team"], "older");
    assert!(!older.alive() && newer.alive(), "{}", stop.text);
}

#[test]
fn a_reopened_terminal_stops_the_team_it_names() {
    let (desks, older, newer) = two_teams();
    desks.close("one");
    desks.close("two");
    desks.leader("again");
    let stop = desks.run("again", "stop --team older").ok();
    assert!(!older.alive() && newer.alive(), "{}", stop.text);
}

#[test]
fn a_reopened_terminal_stops_the_only_team_without_naming_it() {
    let desks = Desks::new();
    desks.leader("one");
    let only = desks.start("one", "only");
    desks.close("one");
    desks.leader("again");
    let stop = desks.run("again", "stop").ok();
    assert!(!only.alive(), "{}", stop.text);
}

// ── RC-0171: what does a family stop report? ──

/// Team family leads team middle, which leads team deepest.
fn family() -> (Desks, [Seat; 3]) {
    let desks = Desks::new();
    desks.leader("one");
    let family = desks.start("one", "family");
    let middle = desks.start(&family.pane, "middle");
    let deepest = desks.start(&middle.pane, "deepest");
    (desks, [family, middle, deepest])
}

/// Every value recorded under this key, at any depth of the receipt.
fn values(receipt: &Value, key: &str) -> Vec<Value> {
    let mut found: Vec<Value> = receipt.get(key).cloned().into_iter().collect();
    match receipt {
        Value::Object(map) => found.extend(map.values().flat_map(|v| values(v, key))),
        Value::Array(list) => found.extend(list.iter().flat_map(|v| values(v, key))),
        _ => {}
    }
    found
}

#[test]
fn a_family_stop_that_fails_partway_names_the_teams_it_stopped() {
    let (desks, [family, middle, deepest]) = family();
    // Someone opened a window in the middle team's session and works outside the
    // workspace there. Stop rightly refuses to close that session.
    let record = desks.team("middle");
    let socket = record["tmux_socket"].as_str().unwrap();
    let session = format!("{}:", record["session_name"].as_str().unwrap());
    let outside = desks.root.join("home");
    let outside = outside.to_str().unwrap();
    desks.tmux(
        Path::new(socket),
        &["new-window", "-d", "-t", &session, "-c", outside, "/bin/sh"],
    );

    let stop = desks.run("one", "stop --team family");

    // Already promised and kept: it stops at the failure and says where.
    assert_eq!(stop.code, 1, "{}", stop.text);
    assert_eq!(values(&stop.json, "descendant"), ["middle"]);
    assert!(family.alive() && middle.alive(), "{}", stop.text);
    assert!(!deepest.alive(), "team deepest was stopped: {}", stop.text);
    assert_eq!(desks.team("deepest")["status"], "shutdown");
    assert!(
        values(&stop.json, "stopped_descendants") == [json!(["deepest"])],
        "team deepest was stopped but the receipt does not say so; \
         its name appears in the receipt: {}\n{}",
        stop.text.contains("deepest"),
        stop.text
    );
}

#[test]
fn a_complete_family_stop_names_the_teams_it_stopped() {
    let (desks, seats) = family();
    let stop = desks.run("one", "stop --team family").ok();
    assert!(seats.iter().all(|seat| !seat.alive()), "{}", stop.text);
    let named = values(&stop.json, "stopped_descendants");
    assert_eq!(named, [json!(["deepest", "middle"])], "{}", stop.text);
}
