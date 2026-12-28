// r6-hermetic-static-guard: real-machine isolation. Every process starts from env_clear with a private HOME, PATH,
// TMPDIR and TMUX_TMPDIR under one owned root. The terminals run on a private TMUX socket below that root, and the
// workspace is a directory inside it. Dropping the root closes its tmux servers and removes it.
//! A finished teammate must close even when a long-stopped teammate of another team
//! once had a PID that this teammate's pane uses today.
//!
//! Field case (2026-12-28): stop rw1-e2e was refused with "protected carrier; pid=49759;
//! recorded_birth=missing; spawned_at=2026-09-26; host booted after the recorded spawn".
//! The record of rw1-e2e was sound. That row belonged to a teammate stopped in September, in
//! another team, and PID 49759 was now the tool server inside the pane of rw1-e2e.
//! On 2026-12-27 the pane process of fv-dev itself had such a PID.
//!
//! Teams, panes, tool servers and stops are real. A test cannot choose which PID the system
//! hands out next, so it writes that one number into the row a real team stop left behind.
//! The September row also predates birth stamps and the last boot; those cases say so.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "support/hermetic.rs"]
mod terminal;

use serde_json::{json, Value};
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_team-agent");

/// The provider. The leader (--desk) runs the commands queued for it. A teammate starts
/// the tool server from its --mcp-config, as Claude does, and then sits idle.
const CLAUDE: &str = r##"#!/bin/sh
if [ "$1" = --version ]; then echo '2.1.322 (Claude Code)'; exit 0; fi
rule=────────────────────────────────────────
printf 'Claude Code\n%s\n❯ \n%s\n' "$rule" "$rule"
exec /usr/bin/perl -MJSON::PP -e '
  $0 = "claude";
  if ($ARGV[0] eq "--desk") {
    my $q = "QUEUE/desk";
    open my $up, ">", "$q.up"; close $up;
    while (1) {
      system("/bin/sh", "$q.sh") if rename "$q.ready", "$q.sh";
      select undef, undef, undef, 0.05;
    }
  }
  my ($at) = grep { $ARGV[$_] eq "--mcp-config" } 0 .. $#ARGV;
  open my $file, "<", $ARGV[$at + 1] or die "mcp config: $!";
  my $server = decode_json(join "", <$file>)->{mcpServers}{team_orchestrator};
  pipe my $in, my $out;
  if (!fork) {
    close $out;
    open STDIN, "<&", $in;
    open STDOUT, ">", "/dev/null";
    open STDERR, ">", "/dev/null";
    %ENV = (%ENV, %{$server->{env} || {}});
    exec $server->{command}, @{$server->{args}};
  }
  close $in;
  $| = 1;
  syswrite $out, "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}\n";
  sleep 1 while 1;
' -- "$@"
"##;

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

fn alive(pid: u64) -> bool {
    unsafe { libc::kill(i32::try_from(pid).unwrap(), 0) == 0 }
}

fn birth(pid: u64) -> String {
    let pid = u32::try_from(pid).unwrap();
    team_agent_contract::host::process::process_birth_identity(pid).unwrap()
}

/// The tool server running below this pane process.
fn tool_server(pane_pid: u64) -> Option<u64> {
    let table = Command::new("/bin/ps")
        .args(["-ww", "-axo", "pid=,ppid=,command="])
        .output()
        .unwrap();
    let table = String::from_utf8_lossy(&table.stdout).into_owned();
    let rows: Vec<(u64, u64, &str)> = table
        .lines()
        .filter_map(|line| {
            let (pid, rest) = line.trim_start().split_once(char::is_whitespace)?;
            let (ppid, command) = rest.trim_start().split_once(char::is_whitespace)?;
            Some((pid.parse().ok()?, ppid.parse().ok()?, command))
        })
        .collect();
    let mut family = vec![pane_pid];
    let mut next = 0;
    while next < family.len() {
        let parent = family[next];
        family.extend(rows.iter().filter(|r| r.1 == parent).map(|r| r.0));
        next += 1;
    }
    rows.iter()
        .find(|r| family.contains(&r.0) && r.2.contains(" mcp-server "))
        .map(|r| r.0)
}

/// A month before this machine last booted.
fn before_boot() -> String {
    let boot: i64 = if cfg!(target_os = "macos") {
        let out = Command::new("/usr/sbin/sysctl")
            .args(["-n", "kern.boottime"])
            .output()
            .unwrap();
        let text = String::from_utf8(out.stdout).unwrap();
        let seconds = text.split("sec = ").nth(1).unwrap();
        seconds.split(',').next().unwrap().parse().unwrap()
    } else {
        let stat = fs::read_to_string("/proc/stat").unwrap();
        let line = stat.lines().find_map(|l| l.strip_prefix("btime "));
        line.unwrap().trim().parse().unwrap()
    };
    chrono::DateTime::from_timestamp(boot - 30 * 86_400, 0)
        .unwrap()
        .to_rfc3339()
}

struct Reply {
    code: i32,
    json: Value,
    text: String,
}

struct Office {
    // Closes every tmux server below the root, then removes the root.
    _owned: terminal::proc_guard::TmuxRoot,
    root: PathBuf,
    /// The teammate whose work is finished, in team today.
    pane: String,
    pane_pid: u64,
    server_pid: u64,
}

impl Office {
    /// Team archive was stopped as a whole, which keeps the PIDs of its teammates on record.
    /// Team today has one teammate, and it is idle.
    fn new() -> Self {
        let owned = terminal::proc_guard::TmuxRoot::new();
        let root = owned.path().canonicalize().unwrap();
        for dir in ["w", "home", "tt", "tmp", "bin", "q"] {
            fs::create_dir(root.join(dir)).unwrap();
        }
        let claude = root.join("bin/claude");
        let queue = root.join("q");
        fs::write(&claude, CLAUDE.replace("QUEUE", queue.to_str().unwrap())).unwrap();
        fs::set_permissions(&claude, fs::Permissions::from_mode(0o755)).unwrap();
        symlink(BIN, root.join("bin/team-agent")).unwrap();
        let mut office = Self {
            _owned: owned,
            root,
            pane: String::new(),
            pane_pid: 0,
            server_pid: 0,
        };
        let desk = "exec claude --desk";
        office.tmux(&["new-session", "-d", "-s", "desk", desk]);

        let start = "--provider claude --model claude-haiku-5-5 --bypass true";
        for args in [
            format!("start former --team archive {start}"),
            "stop --team archive".to_owned(),
            format!("start worker --team today {start}"),
        ] {
            let reply = office.run(&args);
            let ok = reply.code == 0 && reply.json["ok"] == true;
            assert!(ok, "fixture: {args}: {}", reply.text);
        }
        let row = office.row("today", "worker");
        assert_eq!(row["status"], "running", "fixture: {row}");
        office.pane = row["pane_id"].as_str().unwrap().to_owned();
        office.pane_pid = row["pane_pid"].as_u64().unwrap();
        assert_eq!(row["pane_birth_identity"], birth(office.pane_pid));
        office.server_pid = wait_for("the tool server", || tool_server(office.pane_pid));
        assert_ne!(office.server_pid, office.pane_pid);
        let former = office.row("archive", "former");
        assert_eq!(former["status"], "stopped", "fixture: {former}");
        assert!(former["pane_pid"].is_u64(), "fixture: {former}");
        office
    }

    fn tmux(&self, args: &[&str]) {
        let program = terminal::fixture_tmux_binary();
        let bin = program.parent().unwrap().display();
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
            .current_dir(self.root.join("w"))
            .args(["-u", "-f", "/dev/null", "-S"])
            .arg(self.root.join("s"))
            .args(args)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(output.status.success(), "tmux {args:?}: {output:?}");
    }

    /// Type team-agent ARGS in the terminal of the leader.
    fn run(&self, args: &str) -> Reply {
        let file = |ext: &str| self.root.join("q").join(format!("desk.{ext}"));
        wait_for("the leader", || file("up").exists().then_some(()));
        let _ = fs::remove_file(file("code"));
        let q = self.root.join("q/desk");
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

    fn state(&self) -> Value {
        let state = fs::read(self.root.join("w/.team/runtime/state.json")).unwrap();
        serde_json::from_slice(&state).unwrap()
    }

    fn row(&self, team: &str, seat: &str) -> Value {
        self.state()["teams"][team]["agents"][seat].clone()
    }

    fn edit(&self, change: impl FnOnce(&mut Value)) {
        let mut state = self.state();
        change(&mut state);
        let path = self.root.join("w/.team/runtime/state.json");
        fs::write(path.with_extension("tmp"), state.to_string()).unwrap();
        fs::rename(path.with_extension("tmp"), path).unwrap();
    }

    /// The system reused the PID of the former teammate for this process.
    fn former_pid_is_now(&self, pid: u64) {
        self.edit(|state| state["teams"]["archive"]["agents"]["former"]["pane_pid"] = json!(pid));
    }

    /// The same, for a row as old as the one in the field.
    fn old_former_pid_is_now(&self, pid: u64) {
        self.former_pid_is_now(pid);
        self.edit(|state| {
            let former = &mut state["teams"]["archive"]["agents"]["former"];
            former["spawned_at"] = json!(before_boot());
            former
                .as_object_mut()
                .unwrap()
                .remove("pane_birth_identity");
        });
    }

    fn stop(&self) -> Reply {
        self.run("stop worker --team today")
    }

    fn assert_stops(&self) {
        self.assert_done_by("stop worker --team today");
    }

    fn assert_done_by(&self, args: &str) {
        let former = self.row("archive", "former");
        let stop = self.run(args);
        assert!(
            stop.code == 0 && stop.json["ok"] == true,
            "the record of this teammate is sound, so it must stop; pane {} alive: {}\n{}",
            self.pane,
            alive(self.pane_pid),
            stop.text
        );
        for pid in [self.pane_pid, self.server_pid] {
            wait_for("the teammate to exit", || (!alive(pid)).then_some(()));
        }
        assert_eq!(self.row("today", "worker")["status"], "stopped");
        assert_eq!(self.row("archive", "former"), former);
    }

    fn assert_refused(&self, refusal: &str) {
        let before = self.state();
        let stop = self.stop();
        assert!(
            stop.code != 0 && stop.json["ok"] == false && stop.text.contains(refusal),
            "{}",
            stop.text
        );
        self.assert_untouched();
        assert_eq!(self.state()["teams"], before["teams"]);
    }

    fn assert_untouched(&self) {
        std::thread::sleep(Duration::from_millis(500));
        assert!(alive(self.pane_pid) && alive(self.server_pid));
    }
}

// ── A PID from another team's history does not hold a finished teammate open ──

#[test]
fn a_teammate_stops_though_its_tool_server_has_a_pid_recorded_before_the_last_boot() {
    let office = Office::new();
    office.old_former_pid_is_now(office.server_pid);
    office.assert_stops();
}

#[test]
fn a_teammate_stops_though_its_pane_has_a_pid_recorded_before_the_last_boot() {
    let office = Office::new();
    office.old_former_pid_is_now(office.pane_pid);
    office.assert_stops();
}

#[test]
fn a_teammate_stops_though_its_tool_server_has_a_pid_recorded_since_the_last_boot() {
    let office = Office::new();
    office.former_pid_is_now(office.server_pid);
    let former = office.row("archive", "former");
    assert!(former["pane_birth_identity"].is_string(), "{former}");
    assert_ne!(former["pane_birth_identity"], birth(office.server_pid));
    office.assert_stops();
}

#[test]
fn a_team_stops_though_a_tool_server_has_a_pid_recorded_before_the_last_boot() {
    let office = Office::new();
    office.old_former_pid_is_now(office.server_pid);
    office.assert_done_by("stop --team today");
}

// ── What must stay as it is ──

#[test]
fn control_a_team_stops_when_no_pid_was_reused() {
    Office::new().assert_done_by("stop --team today");
}

#[test]
fn control_a_teammate_stops_when_no_pid_was_reused() {
    Office::new().assert_stops();
}

#[test]
fn control_a_stranger_with_a_reused_pid_is_left_alone() {
    struct Stranger(Child);
    impl Drop for Stranger {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let office = Office::new();
    let mut stranger = Stranger(Command::new("/bin/sleep").arg("120").spawn().unwrap());
    office.old_former_pid_is_now(u64::from(stranger.0.id()));
    office.assert_stops();
    assert!(stranger.0.try_wait().unwrap().is_none());
}

/// The old row matches the process exactly, so the PID was not reused: it is that process.
#[test]
fn control_a_process_another_team_still_records_exactly_stays_protected() {
    let office = Office::new();
    office.former_pid_is_now(office.server_pid);
    office.edit(|state| {
        let former = &mut state["teams"]["archive"]["agents"]["former"];
        former["pane_birth_identity"] = json!(birth(office.server_pid));
    });
    office.assert_refused(&format!(
        "cannot retire pane {}: protected carrier; pid={};",
        office.pane, office.server_pid
    ));
}

/// The teammate has no record of its own process, so nothing vouches for the pane.
#[test]
fn control_a_reused_pid_in_a_pane_nothing_vouches_for_is_refused() {
    let office = Office::new();
    office.old_former_pid_is_now(office.pane_pid);
    office.edit(|state| {
        for scope in ["/agents/worker", "/teams/today/agents/worker"] {
            let row = state.pointer_mut(scope).unwrap().as_object_mut().unwrap();
            row.remove("pane_pid");
            row.remove("pane_birth_identity");
        }
    });
    office.assert_refused("unknown physical identity; no lifecycle action performed");
}

/// The teammate's own row is from before the boot: its PID now names some other process.
#[test]
fn control_a_teammate_whose_own_row_predates_the_boot_is_never_signalled() {
    let office = Office::new();
    office.edit(|state| {
        for scope in ["/agents/worker", "/teams/today/agents/worker"] {
            let row = state.pointer_mut(scope).unwrap().as_object_mut().unwrap();
            row.remove("pane_birth_identity");
            row.insert("spawned_at".into(), json!(before_boot()));
        }
    });
    let stop = office.stop();
    office.assert_untouched();
    assert!(!stop.text.contains("panicked"), "{}", stop.text);
}
