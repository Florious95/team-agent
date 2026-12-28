// r6-hermetic-static-guard: real-machine isolation. Every case runs the real CLI inside HermeticTestEnv, with a
// private HOME, workspace and tmux root. Only processes this test started are signalled, each matched by its workspace.
//! A stopped seat's record keeps its old PID, and the OS may hand that number to a process in another seat's pane.
//! Such a record must not hold a pane whose owner is proven, nor that owner's tool servers. Every other claim still does.
//!
//! Panes, process trees and commands are real. The provider is a stand-in named claude that starts a tool launcher,
//! which starts a tool server. Tests cannot choose the next PID, so they write the old record's PID and times.
#![cfg(unix)]
#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

#[path = "support/hermetic.rs"]
mod hermetic;
#[path = "support/provider_stub.rs"]
mod provider_stub;

use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use hermetic::proc_guard::FixtureGroup;
use hermetic::{fixture_tmux_binary, HermeticTestEnv};
use serde_json::{json, Map, Value};
use team_agent_contract::host::process::process_birth_identity;

const TEAM: &str = "live";
/// Teams are read in key order, so one of these comes before the live team and one after it.
const FORMER: &str = "a-former";
const LATER: &str = "z-former";

/// argv: launcher|server|pane --workspace W --team T. The launcher starts the server and waits for it.
/// The pane process becomes another command when it is first asked to exit, and then ignores that and its closed pane.
const TOOLS: &str = r#"
alarm 110;
if ($ARGV[0] eq 'launcher') {
    my $child = fork;
    if ($child) { waitpid $child, 0; exit; }
    exec '/usr/bin/perl', $0, 'server', @ARGV[1..$#ARGV];
}
if ($ARGV[0] eq 'pane') {
    $SIG{HUP} = 'IGNORE';
    $SIG{TERM} = sub { exec {'/usr/bin/perl'} 'claude', $0, 'pane-again', @ARGV[1..$#ARGV] };
    sleep 1 while 1;
}
if ($ARGV[0] eq 'pane-again' || -e "$ARGV[2]/stubborn") { $SIG{TERM} = $SIG{HUP} = 'IGNORE'; }
open my $ready, '>', "$ARGV[2]/ready-$$";
sleep 1 while 1;
"#;

/// Which process of the seat has the old number.
#[derive(Clone, Copy)]
enum Part {
    Pane,
    Launcher,
    Server,
}

/// Why the old record's process is known to be gone.
#[derive(Clone, Copy)]
enum Cause {
    BeforeBoot,
    OtherBirth,
    LateStart,
}

/// Whose stopped record has the old number.
#[derive(Clone, Copy)]
enum Owner {
    OtherTeam,
    SameTeam,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Op {
    StopSeat,
    StopTeam,
    RestartSeat,
    RestartTeam,
    Reset,
    Remove,
}

impl Op {
    fn args(self) -> &'static [&'static str] {
        match self {
            Op::StopSeat => &["stop", "one"],
            Op::StopTeam => &["stop"],
            Op::RestartSeat => &["restart", "one"],
            Op::RestartTeam => &["restart", "--allow-fresh"],
            Op::Reset => &["agent", "reset", "one", "--discard-session"],
            Op::Remove => &[
                "agent",
                "remove",
                "one",
                "--confirm",
                "--from-spec",
                "--force",
            ],
        }
    }
}

struct Reply {
    code: Option<i32>,
    json: Value,
    raw: String,
}

/// A seat's pane process and the tools below it, each with its birth.
#[derive(Debug, PartialEq)]
struct Tree {
    pane: String,
    pids: [u32; 3],
    births: [String; 3],
}

impl Tree {
    fn pid(&self, part: Part) -> u32 {
        self.pids[part as usize]
    }

    fn alive(&self) -> [bool; 3] {
        std::array::from_fn(|at| lives(self.pids[at], &self.births[at]))
    }
}

fn birth(pid: u32) -> String {
    process_birth_identity(pid).expect("fixture: a readable birth")
}

fn lives(pid: u32, birth: &str) -> bool {
    process_birth_identity(pid).ok().as_deref() == Some(birth)
}

fn other_birth(pid: u32) -> String {
    let real = birth(pid);
    let (head, tail) = real.rsplit_once(':').unwrap();
    format!("{head}:{}", tail.parse::<u64>().unwrap() ^ 1)
}

fn until(what: &str, seconds: u64, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(seconds);
    while !ready() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn ago(seconds: i64) -> Value {
    (chrono::Utc::now() - chrono::TimeDelta::seconds(seconds))
        .to_rfc3339()
        .into()
}

fn uptime() -> i64 {
    let boot: i64 = if cfg!(target_os = "macos") {
        let out = Command::new("/usr/sbin/sysctl")
            .args(["-n", "kern.boottime"])
            .output()
            .unwrap();
        let text = String::from_utf8(out.stdout).unwrap();
        text.split(['=', ','])
            .nth(1)
            .unwrap()
            .trim()
            .parse()
            .unwrap()
    } else {
        let stat = std::fs::read_to_string("/proc/stat").unwrap();
        stat.lines()
            .find_map(|line| line.strip_prefix("btime "))
            .unwrap()
            .trim()
            .parse()
            .unwrap()
    };
    chrono::Utc::now().timestamp() - boot
}

fn before_boot() -> Value {
    ago(uptime() + 30 * 24 * 3600)
}

/// The fields of a stopped record whose process is known to be gone.
fn reused(pid: u32, cause: Cause) -> Value {
    match cause {
        Cause::BeforeBoot => json!({"pane_pid": pid, "spawned_at": before_boot()}),
        Cause::OtherBirth => {
            json!({"pane_pid": pid, "spawned_at": ago(60), "pane_birth_identity": other_birth(pid)})
        }
        Cause::LateStart => {
            assert!(
                uptime() > 900,
                "fixture: the host must have been up for 15 minutes"
            );
            json!({"pane_pid": pid, "spawned_at": ago(600)})
        }
    }
}

fn processes() -> Vec<(u32, u32, String)> {
    let out = Command::new("/bin/ps")
        .args(["-axww", "-o", "pid=,ppid=,command="])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.lines()
        .filter_map(|line| {
            let (pid, rest) = line.trim_start().split_once(' ')?;
            let (parent, command) = rest.trim_start().split_once(' ')?;
            Some((pid.parse().ok()?, parent.parse().ok()?, command.to_owned()))
        })
        .collect()
}

/// A running team of two seats, "one" and "two".
struct Office {
    env: HermeticTestEnv,
    ws: PathBuf,
    calls: std::cell::Cell<u32>,
}

impl Office {
    fn new() -> Self {
        Self::with(|_| ())
    }

    fn with(prepare: impl Fn(&PathBuf)) -> Self {
        let env = HermeticTestEnv::for_subprocess_with_leader("m74r");
        let ws = env.workspace("m74");
        prepare(&ws);
        let bin = env.root().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(env.root().join("tools.pl"), TOOLS).unwrap();
        let claude = format!(
            "#!/bin/sh\nif [ \"$1\" = --version ]; then echo '2.1.322 (Claude Code)'; exit 0; fi\n\
             set -- '{}' --workspace '{}' --team {TEAM}\ntools=$1\nshift\n\
             /usr/bin/perl \"$tools\" launcher \"$@\" >/dev/null 2>&1 &\n{}\n\
             if [ -e \"$2/lingering\" ]; then\n\
             exec /usr/bin/perl -e 'exec {{\"/usr/bin/perl\"}} \"claude\", @ARGV' \"$tools\" pane \"$@\"\nfi\n\
             exec /usr/bin/perl -e 'exec {{\"/bin/sleep\"}} \"claude\", \"110\"'\n",
            env.root().join("tools.pl").display(),
            ws.display(),
            provider_stub::claude_ready_printf(),
        );
        std::fs::write(bin.join("claude"), claude).unwrap();
        std::fs::set_permissions(bin.join("claude"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        let source = ws.join("source");
        std::fs::create_dir_all(source.join("agents")).unwrap();
        let team = format!("---\nname: {TEAM}\nobjective: Work.\nprovider: claude\n---\n\nTeam.\n");
        std::fs::write(source.join("TEAM.md"), team).unwrap();
        for seat in ["one", "two"] {
            let role = format!("---\nname: {seat}\nrole: {seat}\nprovider: claude\ntools:\n  - mcp_team\n---\n\nWork.\n");
            std::fs::write(source.join("agents").join(format!("{seat}.md")), role).unwrap();
        }
        let office = Self {
            env,
            ws,
            calls: std::cell::Cell::new(0),
        };
        let started = office.run(&["start", "--from", source.to_str().unwrap()]);
        assert!(
            started.json["ok"] == true,
            "fixture: the team must start: {}",
            started.raw
        );
        office
    }

    fn run(&self, args: &[&str]) -> Reply {
        let call = self.calls.replace(self.calls.get() + 1);
        let [out, err] = ["out", "err"].map(|end| self.env.root().join(format!("{call}.{end}")));
        let mut command = Command::new(env!("CARGO_BIN_EXE_team-agent"));
        command
            .args(args)
            .args(["--team", TEAM, "--workspace"])
            .arg(&self.ws)
            .arg("--json")
            .current_dir(&self.ws);
        let path = std::env::var("PATH").unwrap();
        command.env(
            "PATH",
            format!("{}:{path}", self.env.root().join("bin").display()),
        );
        self.env.configure_command(&mut command);
        command.stdout(Stdio::from(std::fs::File::create(&out).unwrap()));
        command.stderr(Stdio::from(std::fs::File::create(&err).unwrap()));
        let mut child = FixtureGroup::spawn(&mut command, &self.ws, Duration::from_secs(60));
        let code = child.wait().unwrap().code();
        let [out, err] = [out, err].map(|path| std::fs::read_to_string(path).unwrap());
        Reply {
            code,
            json: serde_json::from_str(&out).unwrap_or_default(),
            raw: format!("exit {code:?} {out}{err}"),
        }
    }

    // ---- What is running ----

    fn tmux(&self, args: &[&str]) -> String {
        let socket = self.state()["teams"][TEAM]["tmux_socket"]
            .as_str()
            .expect("fixture: the team's tmux")
            .to_owned();
        let out = Command::new(fixture_tmux_binary())
            .args(["-S", &socket])
            .args(args)
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    fn panes(&self) -> String {
        self.tmux(&[
            "list-panes",
            "-a",
            "-F",
            "#{window_name} #{pane_id} #{pane_pid}",
        ])
    }

    fn tree(&self, seat: &str) -> Tree {
        let row = self.row(TEAM, seat);
        let pane_pid = row["pane_pid"]
            .as_u64()
            .unwrap_or_else(|| panic!("fixture: a recorded pane: {row}"))
            as u32;
        assert_eq!(
            row["pane_birth_identity"],
            birth(pane_pid),
            "fixture: the pane's birth is recorded"
        );
        let mut found = None;
        until("the seat's tools", 20, || {
            let all = processes();
            let below = |mut pid: u32| {
                while pid > 1 && pid != pane_pid {
                    pid = all
                        .iter()
                        .find(|process| process.0 == pid)
                        .map_or(0, |process| process.1);
                }
                pid == pane_pid
            };
            let tool = |name: &str| {
                let tool = format!("tools.pl {name} ");
                all.iter()
                    .find(|process| process.2.contains(&tool) && below(process.0))
                    .map(|process| process.0)
            };
            found = tool("launcher").zip(tool("server"));
            found.is_some_and(|(_, server)| self.ws.join(format!("ready-{server}")).exists())
        });
        let (launcher, server) = found.unwrap();
        let pids = [pane_pid, launcher, server];
        Tree {
            pane: row["pane_id"].as_str().unwrap().to_owned(),
            pids,
            births: pids.map(birth),
        }
    }

    // ---- Records ----

    fn state(&self) -> Value {
        serde_json::from_slice(&std::fs::read(self.ws.join(".team/runtime/state.json")).unwrap())
            .unwrap()
    }

    fn row(&self, team: &str, seat: &str) -> Value {
        self.state()["teams"][team]["agents"][seat].clone()
    }

    fn edit(&self, change: impl FnOnce(&mut Value)) {
        let mut state = self.state();
        change(&mut state);
        let path = self.ws.join(".team/runtime/state.json");
        std::fs::write(path.with_extension("new"), state.to_string()).unwrap();
        std::fs::rename(path.with_extension("new"), path).unwrap();
    }

    /// Changes a live team's row and its copy at the top level.
    fn edit_row(&self, seat: &str, change: impl Fn(&mut Map<String, Value>)) {
        self.edit(|state| {
            change(
                state["teams"][TEAM]["agents"][seat]
                    .as_object_mut()
                    .unwrap(),
            );
            if let Some(row) = state["agents"].get_mut(seat).and_then(Value::as_object_mut) {
                change(row);
            }
        });
    }

    /// Another team's only seat, stopped unless the fields say otherwise.
    fn record(&self, team: &str, fields: Value) {
        let mut row = json!({"agent_id": "former", "provider": "claude", "status": "stopped", "explicit_stop": true});
        row.as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        self.edit(|state| {
            state["teams"][team] = json!({
                "team_id": team, "team_key": team, "status": "shutdown", "session_name": format!("team-{team}"),
                "workspace": self.ws, "tmux_socket": state["teams"][TEAM]["tmux_socket"], "agents": {"former": row},
            });
        });
    }

    /// The stopped seat "two" of the same team, or another team's seat, now has this process's number.
    fn collide(&self, owner: Owner, pid: u32, cause: Cause) {
        let fields = reused(pid, cause);
        match owner {
            Owner::OtherTeam => self.record(FORMER, fields),
            Owner::SameTeam => {
                let stopped = self.run(&["stop", "two"]);
                assert!(
                    stopped.json["ok"] == true,
                    "fixture: two must stop: {}",
                    stopped.raw
                );
                assert_eq!(self.row(TEAM, "two")["status"], "stopped");
                self.edit_row("two", |row| {
                    row.remove("pane_birth_identity");
                    row.extend(fields.as_object().unwrap().clone());
                });
            }
        }
    }

    fn claims(&self) -> Value {
        let fields = |row: Value| {
            ["status", "pane_pid", "pane_birth_identity", "spawned_at"].map(|key| row[key].clone())
        };
        json!([
            fields(self.row(FORMER, "former")),
            fields(self.row(LATER, "former"))
        ])
    }

    // ---- Outcomes ----

    /// The command answers success, and nothing of the old seat is left running.
    fn completes(&self, op: Op, old: &Tree) {
        let claims = self.claims();
        let second = self.row(TEAM, "two");
        let reply = self.run(op.args());
        assert!(
            reply.code == Some(0) && reply.json["ok"] == true,
            "{op:?} must succeed: {}",
            reply.raw
        );
        until("the old processes to exit", 5, || old.alive() == [false; 3]);
        assert!(
            !self.panes().contains(&format!("one {} ", old.pane)),
            "{op:?} leaves the old pane: {}",
            self.panes()
        );
        assert_eq!(
            self.claims(),
            claims,
            "{op:?} must not rewrite another team's record"
        );
        let row = self.row(TEAM, "one");
        match op {
            Op::StopSeat | Op::StopTeam => assert_eq!(row["status"], "stopped", "{row}"),
            Op::Remove => assert_eq!(row, Value::Null),
            Op::RestartSeat | Op::RestartTeam | Op::Reset => {
                assert_eq!(row["status"], "running", "{row}");
                assert_ne!(
                    self.tree("one").pids[0],
                    old.pids[0],
                    "a new process: {row}"
                );
            }
        }
        if !matches!(op, Op::StopTeam | Op::RestartTeam) {
            assert_eq!(
                self.row(TEAM, "two")["status"],
                second["status"],
                "{op:?} must leave the other seat alone"
            );
        }
        if op == Op::StopTeam {
            assert_eq!(
                self.state()["teams"][TEAM]["status"],
                "shutdown",
                "{}",
                reply.raw
            );
        }
    }

    /// The command fails, and the seat's processes, pane and record are as they were.
    fn refuses(&self, op: Op, seat: &Tree) -> Reply {
        let (claims, row, panes) = (self.claims(), self.row(TEAM, "one"), self.panes());
        let reply = self.run(op.args());
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(
            seat.alive(),
            [true; 3],
            "{op:?} must signal nothing: {}",
            reply.raw
        );
        assert!(
            reply.code != Some(0) && reply.json["ok"] != true,
            "{op:?} must be refused: {}",
            reply.raw
        );
        assert_eq!(self.claims(), claims);
        assert_eq!(
            self.row(TEAM, "one")["status"],
            row["status"],
            "{}",
            reply.raw
        );
        assert!(
            self.panes().contains(&format!("one {} ", seat.pane)),
            "{op:?} must keep the pane: {panes}"
        );
        if op == Op::StopTeam {
            assert_ne!(
                self.state()["teams"][TEAM]["status"],
                "shutdown",
                "{}",
                reply.raw
            );
        } else {
            assert!(
                reply.raw.contains("protected carrier"),
                "{op:?} must name the fence: {}",
                reply.raw
            );
            assert_eq!(self.panes(), panes, "{op:?} must not touch any pane");
        }
        reply
    }
}

impl Drop for Office {
    fn drop(&mut self) {
        if let Ok(state) = std::fs::read(self.ws.join(".team/runtime/state.json")) {
            let state: Value = serde_json::from_slice(&state).unwrap_or_default();
            if let Some(socket) = state["teams"][TEAM]["tmux_socket"].as_str() {
                let _ = Command::new(fixture_tmux_binary())
                    .args(["-S", socket, "kill-server"])
                    .output();
            }
        }
        // Tool servers and the team's own background process carry this test's unique workspace in their arguments.
        let marker = format!("--workspace {}", self.ws.display());
        for (pid, _, command) in processes() {
            if command.contains(&marker) {
                let pid = nix::unistd::Pid::from_raw(pid as i32);
                let _ = nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGKILL);
            }
        }
    }
}

/// A proven seat is retired although a stopped record has the number of one of its processes.
fn retires(op: Op, owner: Owner, part: Part, cause: Cause) {
    let office = Office::new();
    let seat = office.tree("one");
    office.collide(owner, seat.pid(part), cause);
    office.completes(op, &seat);
}

/// Another team's record holds the seat's tool server.
fn holds(op: Op, fields: impl Fn(u32) -> Value) {
    let office = Office::new();
    let seat = office.tree("one");
    office.record(FORMER, fields(seat.pid(Part::Server)));
    office.refuses(op, &seat);
}

fn exact(pid: u32) -> Value {
    json!({"pane_pid": pid, "spawned_at": ago(30), "pane_birth_identity": birth(pid)})
}

fn with(mut fields: Value, key: &str, value: impl Into<Value>) -> Value {
    fields[key] = value.into();
    fields
}

// ---- Red: a stopped record's old number holds a proven seat ----

#[test]
fn stop_ignores_another_teams_number_from_before_the_boot_on_the_pane() {
    retires(
        Op::StopSeat,
        Owner::OtherTeam,
        Part::Pane,
        Cause::BeforeBoot,
    );
}

#[test]
fn stop_ignores_another_teams_number_with_another_birth_on_a_child() {
    retires(
        Op::StopSeat,
        Owner::OtherTeam,
        Part::Launcher,
        Cause::OtherBirth,
    );
}

#[test]
fn stop_ignores_another_teams_number_that_started_too_late_on_a_grandchild() {
    retires(
        Op::StopSeat,
        Owner::OtherTeam,
        Part::Server,
        Cause::LateStart,
    );
}

#[test]
fn stop_ignores_a_stopped_teammates_number_with_another_birth_on_the_pane() {
    retires(Op::StopSeat, Owner::SameTeam, Part::Pane, Cause::OtherBirth);
}

#[test]
fn stop_ignores_a_stopped_teammates_number_from_before_the_boot_on_a_grandchild() {
    retires(
        Op::StopSeat,
        Owner::SameTeam,
        Part::Server,
        Cause::BeforeBoot,
    );
}

#[test]
fn stop_ignores_a_stopped_teammates_number_that_started_too_late_on_a_child() {
    retires(
        Op::StopSeat,
        Owner::SameTeam,
        Part::Launcher,
        Cause::LateStart,
    );
}

#[test]
fn team_stop_ignores_another_teams_number_with_another_birth_on_the_pane() {
    retires(
        Op::StopTeam,
        Owner::OtherTeam,
        Part::Pane,
        Cause::OtherBirth,
    );
}

#[test]
fn team_stop_ignores_another_teams_number_from_before_the_boot_on_a_grandchild() {
    retires(
        Op::StopTeam,
        Owner::OtherTeam,
        Part::Server,
        Cause::BeforeBoot,
    );
}

#[test]
fn team_stop_ignores_a_stopped_teammates_number_that_started_too_late_on_a_child() {
    retires(
        Op::StopTeam,
        Owner::SameTeam,
        Part::Launcher,
        Cause::LateStart,
    );
}

#[test]
fn seat_restart_ignores_another_teams_number_from_before_the_boot() {
    retires(
        Op::RestartSeat,
        Owner::OtherTeam,
        Part::Server,
        Cause::BeforeBoot,
    );
}

#[test]
fn seat_restart_ignores_a_stopped_teammates_number() {
    retires(
        Op::RestartSeat,
        Owner::SameTeam,
        Part::Pane,
        Cause::OtherBirth,
    );
}

#[test]
fn team_restart_ignores_another_teams_number_on_the_pane_it_replaces() {
    retires(
        Op::RestartTeam,
        Owner::OtherTeam,
        Part::Pane,
        Cause::OtherBirth,
    );
}

#[test]
fn team_restart_ignores_a_stopped_teammates_number() {
    retires(
        Op::RestartTeam,
        Owner::SameTeam,
        Part::Server,
        Cause::LateStart,
    );
}

#[test]
fn reset_ignores_another_teams_number_that_started_too_late() {
    retires(Op::Reset, Owner::OtherTeam, Part::Server, Cause::LateStart);
}

#[test]
fn reset_ignores_a_stopped_teammates_number() {
    retires(Op::Reset, Owner::SameTeam, Part::Pane, Cause::BeforeBoot);
}

#[test]
fn remove_ignores_another_teams_number_with_another_birth() {
    retires(
        Op::Remove,
        Owner::OtherTeam,
        Part::Launcher,
        Cause::OtherBirth,
    );
}

#[test]
fn remove_ignores_a_stopped_teammates_number() {
    retires(Op::Remove, Owner::SameTeam, Part::Server, Cause::BeforeBoot);
}

/// A record that carries a birth for its pane has none for its other PIDs, so those are judged by time.
#[test]
fn stop_ignores_an_old_number_recorded_for_a_process_other_than_the_pane() {
    let office = Office::new();
    let seat = office.tree("one");
    office.record(
        FORMER,
        json!({"child_pid": seat.pid(Part::Server), "spawned_at": before_boot()}),
    );
    office.completes(Op::StopSeat, &seat);
}

#[test]
fn stop_ignores_two_old_records_of_one_number() {
    let office = Office::new();
    let seat = office.tree("one");
    office.record(FORMER, reused(seat.pid(Part::Server), Cause::BeforeBoot));
    office.record(LATER, reused(seat.pid(Part::Server), Cause::OtherBirth));
    office.completes(Op::StopSeat, &seat);
}

/// The pane process is still running after the first sweep and after its pane has closed. A later sweep ends it.
fn lingers(old_record: Option<Cause>) {
    let office = Office::with(|ws| std::fs::write(ws.join("lingering"), "").unwrap());
    let seat = office.tree("one");
    if let Some(cause) = old_record {
        office.record(FORMER, reused(seat.pid(Part::Pane), cause));
    }
    office.completes(Op::StopTeam, &seat);
}

#[test]
fn team_stop_ends_a_process_that_outlives_its_pane_despite_a_record_from_before_the_boot() {
    lingers(Some(Cause::BeforeBoot));
}

#[test]
fn team_stop_ends_a_process_that_outlives_its_pane_despite_a_record_with_another_birth() {
    lingers(Some(Cause::OtherBirth));
}

/// The launcher exits when asked, so the server loses its parent and outlives the pane.
fn survivor(old_record: Option<Cause>) {
    let office = Office::with(|ws| std::fs::write(ws.join("stubborn"), "").unwrap());
    let seat = office.tree("one");
    let server = seat.pid(Part::Server);
    if let Some(cause) = old_record {
        office.record(FORMER, reused(server, cause));
    }
    let reply = office.run(Op::StopTeam.args());
    assert_eq!(
        seat.alive(),
        [false, false, true],
        "the pane closes and the server outlives it: {}",
        reply.raw
    );
    fn listed(value: &Value, pid: u32) -> bool {
        match value {
            Value::Object(map) => map.iter().any(|(key, value)| {
                let here = key == "processes"
                    && value
                        .as_array()
                        .is_some_and(|all| all.iter().any(|p| p["pid"] == pid));
                here || listed(value, pid)
            }),
            Value::Array(items) => items.iter().any(|item| listed(item, pid)),
            _ => false,
        }
    }
    assert!(
        listed(&reply.json, server),
        "the residuals must list the server {server}: {}",
        reply.raw
    );
    assert!(
        reply.code != Some(0) && reply.json["ok"] != true,
        "a survivor is not a clean stop: {}",
        reply.raw
    );
    assert_ne!(
        office.state()["teams"][TEAM]["status"],
        "shutdown",
        "{}",
        reply.raw
    );
}

#[test]
fn team_stop_lists_a_surviving_server_whose_number_is_in_a_record_from_before_the_boot() {
    survivor(Some(Cause::BeforeBoot));
}

#[test]
fn team_stop_lists_a_surviving_server_whose_number_is_in_a_record_with_another_birth() {
    survivor(Some(Cause::OtherBirth));
}

// ---- Control: without an old record every command works ----

fn works(op: Op) {
    let office = Office::new();
    let seat = office.tree("one");
    office.completes(op, &seat);
}

#[test]
fn control_stop_works() {
    works(Op::StopSeat);
}

#[test]
fn control_team_stop_works() {
    works(Op::StopTeam);
}

#[test]
fn control_seat_restart_works() {
    works(Op::RestartSeat);
}

#[test]
fn control_team_restart_works() {
    works(Op::RestartTeam);
}

#[test]
fn control_reset_works() {
    works(Op::Reset);
}

#[test]
fn control_remove_works() {
    works(Op::Remove);
}

#[test]
fn control_team_stop_lists_a_surviving_server() {
    survivor(None);
}

#[test]
fn control_team_stop_ends_a_process_that_outlives_its_pane() {
    lingers(None);
}

// ---- Control: any other claim still holds the seat ----

#[test]
fn control_a_stopped_record_that_matches_exactly_holds_every_command() {
    for op in [
        Op::StopSeat,
        Op::RestartSeat,
        Op::Reset,
        Op::Remove,
        Op::RestartTeam,
        Op::StopTeam,
    ] {
        holds(op, exact);
    }
}

#[test]
fn control_a_running_record_holds_a_reused_number() {
    for op in [Op::StopSeat, Op::StopTeam] {
        holds(op, |pid| {
            with(reused(pid, Cause::OtherBirth), "status", "running")
        });
    }
}

#[test]
fn control_a_record_whose_birth_was_not_captured_holds() {
    for op in [Op::StopSeat, Op::StopTeam] {
        holds(op, |pid| {
            with(exact(pid), "pane_birth_identity", Value::Null)
        });
    }
}

#[test]
fn control_a_missing_birth_holds_even_from_before_the_boot() {
    for op in [Op::StopSeat, Op::StopTeam] {
        holds(op, |pid| {
            with(
                reused(pid, Cause::BeforeBoot),
                "pane_birth_identity",
                Value::Null,
            )
        });
    }
}

#[test]
fn control_a_malformed_birth_holds() {
    for spawned_at in [before_boot(), ago(60)] {
        holds(
            Op::StopSeat,
            |pid| json!({"pane_pid": pid, "spawned_at": spawned_at, "pane_birth_identity": "unknown"}),
        );
    }
    holds(Op::StopTeam, |pid| {
        with(
            reused(pid, Cause::BeforeBoot),
            "pane_birth_identity",
            "unknown",
        )
    });
}

#[test]
fn control_the_same_birth_holds_even_from_before_the_boot() {
    for op in [Op::StopSeat, Op::StopTeam] {
        holds(op, |pid| with(exact(pid), "spawned_at", before_boot()));
    }
}

/// The stronger claim wins in either reading order.
#[test]
fn control_an_exact_claim_beats_an_old_record_of_the_same_number() {
    for (old, live) in [(FORMER, LATER), (LATER, FORMER)] {
        for op in [Op::StopSeat, Op::StopTeam] {
            let office = Office::new();
            let seat = office.tree("one");
            office.record(old, reused(seat.pid(Part::Server), Cause::BeforeBoot));
            office.record(live, exact(seat.pid(Part::Server)));
            office.refuses(op, &seat);
        }
    }
}

#[test]
fn control_a_running_teammates_claim_holds() {
    let office = Office::new();
    let seat = office.tree("one");
    let fields = reused(seat.pid(Part::Server), Cause::OtherBirth);
    office.edit_row("two", |row| row.extend(fields.as_object().unwrap().clone()));
    assert_eq!(office.row(TEAM, "two")["status"], "running");
    office.refuses(Op::StopSeat, &seat);
}

/// The tmux server is above the pane, and other panes depend on it.
#[test]
fn control_an_old_number_above_the_pane_holds() {
    for op in [Op::StopSeat, Op::StopTeam] {
        let office = Office::new();
        let seat = office.tree("one");
        let server = office
            .tmux(&["display-message", "-p", "#{pid}"])
            .parse()
            .unwrap();
        office.record(FORMER, reused(server, Cause::BeforeBoot));
        office.refuses(op, &seat);
    }
}

#[test]
fn control_a_seat_without_a_recorded_birth_is_not_proven() {
    let office = Office::new();
    let seat = office.tree("one");
    office.edit_row("one", |row| drop(row.remove("pane_birth_identity")));
    office.record(FORMER, reused(seat.pid(Part::Pane), Cause::BeforeBoot));
    office.refuses(Op::StopSeat, &seat);
}

/// The seat's own record says its process is gone, so the process in its pane is never signalled.
#[test]
fn control_a_seat_whose_own_record_is_old_is_never_signalled() {
    for op in [Op::StopSeat, Op::StopTeam] {
        let office = Office::new();
        let seat = office.tree("one");
        let other = other_birth(seat.pid(Part::Pane));
        office.edit_row("one", |row| {
            drop(row.insert("pane_birth_identity".into(), other.clone().into()))
        });
        office.record(FORMER, reused(seat.pid(Part::Server), Cause::BeforeBoot));
        let reply = office.run(op.args());
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(
            seat.alive(),
            [true; 3],
            "{op:?} must signal nothing: {}",
            reply.raw
        );
    }
}

/// A pane no record vouches for, as an interrupted start leaves behind.
#[test]
fn control_an_unrecorded_pane_with_an_old_number_is_not_replaced() {
    let office = Office::new();
    let session = office.state()["teams"][TEAM]["session_name"]
        .as_str()
        .unwrap()
        .to_owned();
    let stopped = office.run(&["stop", "one"]);
    assert!(stopped.json["ok"] == true, "fixture: {}", stopped.raw);
    let window = [
        "new-window",
        "-d",
        "-t",
        &format!("={session}:"),
        "-n",
        "one",
        "-P",
        "-F",
        "#{pane_pid}",
    ];
    let pid = office
        .tmux(&[&window[..], &["exec sleep 100"]].concat())
        .parse()
        .unwrap();
    office.record(FORMER, reused(pid, Cause::OtherBirth));
    let (born, panes) = (birth(pid), office.panes());
    let reply = office.run(&["start", "one"]);
    assert!(
        reply.code != Some(0) && reply.json["ok"] != true,
        "the pane is not proven: {}",
        reply.raw
    );
    assert!(reply.raw.contains("protected carrier"), "{}", reply.raw);
    assert!(lives(pid, &born), "it must not be signalled");
    assert_eq!(office.panes(), panes);
}

/// A process outside every pane that now has the old number is left alone and holds nothing.
#[test]
fn control_a_stranger_with_an_old_number_keeps_running() {
    for op in [Op::StopSeat, Op::StopTeam] {
        let office = Office::new();
        let seat = office.tree("one");
        let stranger = FixtureGroup::presence(office.env.root(), Duration::from_secs(100));
        let born = birth(stranger.id());
        office.record(FORMER, reused(stranger.id(), Cause::BeforeBoot));
        office.completes(op, &seat);
        assert!(
            lives(stranger.id(), &born),
            "{op:?} must not signal a stranger"
        );
    }
}
