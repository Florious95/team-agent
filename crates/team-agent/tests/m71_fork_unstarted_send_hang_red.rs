//! M71: a fork of a Pi seat reports success only once Pi has been released into its new pane.
//!
//! Every fork runs the real binary on a private tmux server. Only Pi is scripted: in its terminal,
//! direct RPC and relayed RPC forms. A tmux shim ahead of the real one can fail the release signal,
//! so each failure after the spawn can be judged by what is left: panes, rows, manifests and files.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "support/hermetic.rs"]
mod hermetic;

use hermetic::{proc_guard::TmuxRoot, HermeticTestEnv};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_team-agent");
const SOURCE: &str = "analyst";
const SIBLING: &str = "writer";
const TARGET: &str = "reviewer";

const TERMINAL: Form = Form {
    args: None,
    relay: false,
};
const DIRECT_RPC: Form = Form {
    args: Some(r#"["--mode","rpc"]"#),
    relay: false,
};
const RELAYED_RPC: Form = Form {
    args: Some(r#"["--mode","rpc"]"#),
    relay: true,
};

#[derive(Clone, Copy)]
struct Form {
    args: Option<&'static str>,
    relay: bool,
}

/// Leaves <name>.launched when it runs and <name>.submitted for each prompt it accepts.
/// With <name>.record present it also adds a record to its session before doing anything else.
const PI: &str = r#"#!/usr/bin/env node
process.title = 'pi';
const fs = require('node:fs'), path = require('node:path');
const args = process.argv.slice(2);
if (args.includes('--version')) { console.log('1.6.0'); process.exit(0); }
if (args.includes('--list-models')) { console.log('provider model\nfixture test-model'); process.exit(0); }
const arg = flag => args[args.indexOf(flag) + 1];
const name = arg('--name'), extension = arg('-e'), rpc = arg('--mode') === 'rpc';
const first = file => fs.readFileSync(file, 'utf8').split('\n')[0];
const config = JSON.parse(first(extension).split(' = ')[1].replace(/;$/, ''));
let id, session;
if (args.includes('--session')) {
  session = arg('--session');
  id = JSON.parse(first(session)).id;
} else {
  id = arg('--session-id');
  const dir = arg('--session-dir'), timestamp = new Date().toISOString();
  fs.mkdirSync(dir, {recursive:true});
  session = path.join(dir, id + '.jsonl');
  fs.writeFileSync(session, JSON.stringify({type:'session', version:3, cwd:process.cwd(), id, timestamp}) + '\n');
}
let turns = 0;
const record = content => fs.appendFileSync(session, JSON.stringify({type:'message', id:name + turns++,
  parentId:null, timestamp:new Date().toISOString(),
  message:{role:'user', content, timestamp:Date.now()}}) + '\n');
if (fs.existsSync(name + '.record')) { record('written after release'); fs.writeFileSync(name + '.recorded', ''); }
fs.writeFileSync(name + '.launched', id);
const accept = text => { record(text); fs.appendFileSync(name + '.submitted', text); };
const ready = () => config.editorSubmitGeneration &&
  fs.writeFileSync(path.join(path.dirname(extension), 'editor-submit-ready'), config.editorSubmitGeneration);
let input = '';
if (rpc) {
  const server = require('node:child_process').spawn(config.command, config.args, {stdio:['pipe', 'ignore', 'ignore']});
  const call = (id, method, params) => server.stdin.write(JSON.stringify({jsonrpc:'2.0', id, method, params}) + '\n');
  call(1, 'initialize', {protocolVersion:'2024-11-05', capabilities:{}, clientInfo:{name:'pi', version:'1.6.0'}});
  call(2, 'tools/list', {});
  const data = () => ({sessionId:id, sessionFile:session, cwd:process.cwd(), model:{provider:'fixture', id:'test-model'},
    isStreaming:false, isCompacting:false, pendingMessageCount:0});
  process.stdin.on('data', chunk => {
    input += chunk;
    for (let end; (end = input.indexOf('\n')) >= 0; input = input.slice(end + 1)) {
      const request = JSON.parse(input.slice(0, end));
      if (request.type === 'prompt') accept(request.message);
      process.stdout.write(JSON.stringify({id:request.id, type:'response', command:request.type, success:true,
        data:request.type === 'get_state' ? data() : {disposition:'started'}}) + '\n');
    }
  });
  process.stdin.on('end', () => process.exit(0));
} else {
  process.stdin.setRawMode(true);
  const border = '─'.repeat(60);
  process.stdout.write('\x1b[?2004h\r\n' + border + '\r\n\r\n' + border + '\r\n ~/fixture  0%/200k  test-model');
  process.stdin.on('data', data => {
    input += data;
    if (input.startsWith('\x1b[200~') && input.endsWith('\x1b[201~\r')) { accept(input.slice(6, -7)); input = ''; }
  });
}
ready();
setTimeout(() => process.exit(1), 100000);
"#;

/// Passes everything through except the release signal, which obeys the ROOT/fault file.
const TMUX: &str = r#"#!/bin/sh
case " $* " in
*" wait-for -S team-agent-publish-"*)
    fault=$(cat 'ROOT/fault' 2>/dev/null)
    : > 'ROOT/signalled'
    settle() {
        i=0
        while [ ! -e "$1" ] && [ $i -lt 200 ]; do sleep 0.05; i=$((i+1)); done
    }
    case "$fault" in
    refuse) echo 'fixture: release refused' >&2; exit 1;;
    superseded) node 'ROOT/supersede.js'; echo 'fixture: release refused' >&2; exit 1;;
    after-record) 'REAL' "$@"; settle 'WS/reviewer.recorded'; echo 'fixture: release refused' >&2; exit 1;;
    audit) 'REAL' "$@"; settle 'WS/reviewer.launched'
        mv 'WS/.team/logs/events.jsonl' 'WS/.team/logs/events.saved' && mkdir 'WS/.team/logs/events.jsonl'
        exit 0;;
    esac;;
esac
exec 'REAL' "$@"
"#;

fn executable(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

fn files(root: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(root).into_iter().flatten().flatten() {
        match entry.file_type() {
            Ok(kind) if kind.is_dir() => files(&entry.path(), out),
            Ok(kind) if kind.is_file() => out.push(entry.path()),
            _ => {}
        }
    }
}

struct Rig {
    env: HermeticTestEnv,
    sockets: TmuxRoot,
    ws: PathBuf,
    form: Form,
}

impl Drop for Rig {
    /// Stops the private tmux server first: the relay's MCP server logs its exit into the workspace,
    /// which would bring the removed directory back.
    fn drop(&mut self) {
        self.sockets.close();
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let log = fs::read_to_string(self.ws.join(".team/logs/events.jsonl"));
            let log = log.unwrap_or_default();
            let count = |event: &str| log.matches(event).count();
            if count("mcp.server_started") <= count("mcp.server_exit") {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// Everything a failed fork must leave as it was.
#[derive(Debug, PartialEq)]
struct Before {
    panes: BTreeSet<String>,
    peers: Vec<Value>,
    spec: String,
    files: BTreeMap<PathBuf, Vec<u8>>,
}

impl Rig {
    /// A team with a source seat that has a captured conversation.
    fn new(form: Form) -> Self {
        let env = HermeticTestEnv::for_subprocess_with_leader("m71r");
        let ws = env.workspace("pi");
        let root = env.root();
        let real = hermetic::fixture_tmux_binary();
        executable(&root.join("pi"), PI);
        executable(
            &root.join("tmux"),
            &TMUX
                .replace("ROOT", root.to_str().unwrap())
                .replace("WS", ws.to_str().unwrap())
                .replace("REAL", real.to_str().unwrap()),
        );
        let rig = Self {
            env,
            sockets: TmuxRoot::new(),
            ws,
            form,
        };
        rig.start(SOURCE);
        rig.send(SOURCE, "source-question");
        let row = rig.row(SOURCE);
        assert_eq!(row["capture_state"], "captured", "fixture source: {row}");
        rig
    }

    fn with_sibling() -> Self {
        let rig = Self::new(TERMINAL);
        rig.start(SIBLING);
        rig
    }

    fn fault(&self, fault: &str) {
        fs::write(self.env.root().join("fault"), fault).unwrap();
        let _ = fs::remove_file(self.env.root().join("signalled"));
    }

    fn signalled(&self) -> bool {
        self.env.root().join("signalled").exists()
    }

    fn run(&self, limit: u64, args: &[&str]) -> Output {
        let mut cmd = Command::new(BIN);
        cmd.current_dir(&self.ws)
            .args(args)
            .arg("--workspace")
            .arg(&self.ws)
            .args(["--team", "qa", "--json"]);
        self.env.configure_command(&mut cmd);
        hermetic::remove_actions_job_env(&mut cmd);
        let path = std::env::join_paths(
            std::iter::once(self.env.root().to_path_buf())
                .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
        )
        .unwrap();
        cmd.env("PATH", path)
            .env_remove("PI_CODING_AGENT_DIR")
            .env_remove("PI_CODING_AGENT_SESSION_DIR")
            .env("TMPDIR", self.sockets.path())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if self.form.relay {
            cmd.env("TEAM_AGENT_PI_RPC_RELAY", "1");
        }
        self.sockets.configure(&mut cmd);
        let mut child = cmd.spawn().unwrap();
        let deadline = Instant::now() + Duration::from_secs(limit);
        while child.try_wait().unwrap().is_none() {
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("{args:?} did not return within {limit}s");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        child.wait_with_output().unwrap()
    }

    fn launch(&self, name: &str, provider: &str) -> Output {
        let mut args = vec!["start", name, "--provider", provider];
        if provider == "pi" {
            args.extend(["--model", "fixture/test-model"]);
            if let Some(list) = self.form.args {
                args.extend(["--cli-args", list]);
            }
        }
        args.extend(["--role", "Answer questions."]);
        self.run(45, &args)
    }

    fn start(&self, name: &str) {
        let out = self.launch(name, "pi");
        assert!(out.status.success(), "fixture start {name}: {out:?}");
    }

    fn fork(&self) -> Output {
        self.fork_from(SOURCE)
    }

    fn fork_from(&self, source: &str) -> Output {
        self.run(45, &["agent", "fork", source, "--as", TARGET])
    }

    /// The first live message, answered well inside the 60 s a blocked editor would take.
    fn send(&self, name: &str, text: &str) {
        let out = self.run(25, &["send", name, text, "--detail"]);
        let receipt: Value = serde_json::from_slice(&out.stdout).unwrap_or_default();
        assert!(
            out.status.success() && receipt["status"] == "sent" && receipt["live"] == true,
            "send to {name}: {out:?}"
        );
        let submitted = self.ws.join(format!("{name}.submitted"));
        self.wait(5, &format!("{name} never received the message"), || {
            fs::read_to_string(&submitted).is_ok_and(|got| got.contains(text))
        });
    }

    #[track_caller]
    fn wait(&self, seconds: u64, what: &str, done: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(seconds);
        while !done() {
            assert!(
                Instant::now() < deadline,
                "{what}; still gated: {:?}; {TARGET}: {}",
                self.waiters(),
                self.row(TARGET)
            );
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    fn team(&self) -> Value {
        let state: Value =
            serde_json::from_slice(&fs::read(self.ws.join(".team/runtime/state.json")).unwrap())
                .unwrap();
        state["teams"]["qa"].clone()
    }

    fn row(&self, name: &str) -> Value {
        self.team()["agents"][name].clone()
    }

    fn panes(&self) -> BTreeSet<String> {
        let out = Command::new(hermetic::fixture_tmux_binary())
            .args(["-S", self.team()["tmux_socket"].as_str().unwrap()])
            .args([
                "list-panes",
                "-a",
                "-F",
                "#{pane_id} #{pane_pid} #{window_name}",
            ])
            .output()
            .unwrap();
        assert!(out.status.success(), "list panes: {out:?}");
        String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    /// Live tmux clients of this private server that still wait for a release signal.
    fn waiters(&self) -> Vec<String> {
        let root = self.sockets.path().file_name().unwrap().to_str().unwrap();
        let out = Command::new("/bin/ps")
            .args(["-ww", "-axo", "args="])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter(|line| {
                line.split_whitespace().nth(1) == Some("-S")
                    && line.contains(root)
                    && line.contains(" wait-for team-agent-publish-")
            })
            .map(str::to_owned)
            .collect()
    }

    fn manifest_path(&self, name: &str) -> PathBuf {
        self.ws
            .join(".team/station-v1/qa/seats")
            .join(format!("{name}.json"))
    }

    fn manifest(&self, name: &str) -> Value {
        fs::read(self.manifest_path(name))
            .map(|bytes| serde_json::from_slice(&bytes).unwrap())
            .unwrap_or_default()
    }

    /// Session files that name a parent: the copies a fork makes.
    fn copies(&self) -> Vec<PathBuf> {
        let mut found = Vec::new();
        files(self.env.root(), &mut found);
        found.retain(|path| {
            path.extension().is_some_and(|e| e == "jsonl")
                && fs::read_to_string(path).is_ok_and(|text| {
                    text.lines()
                        .next()
                        .and_then(|line| serde_json::from_str::<Value>(line).ok())
                        .is_some_and(|head| head["parentSession"].is_string())
                })
        });
        found
    }

    fn forks(&self) -> Vec<Value> {
        fs::read_to_string(self.ws.join(".team/logs/events.jsonl"))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|event| event["event"] == "context_fork")
            .collect()
    }

    fn role_file(&self) -> PathBuf {
        self.ws
            .join(".team/dynamic-role-files")
            .join(format!("{TARGET}.md"))
    }

    fn before(&self) -> Before {
        let team = self.team();
        let keys = [
            "status",
            "pane_id",
            "pane_pid",
            "spawned_at",
            "session_id",
            "rollout_path",
            "station_instance_id",
            "dynamic_role_file",
        ];
        let peers = [SOURCE, SIBLING].map(|name| {
            keys.iter()
                .map(|&key| team["agents"][name][key].clone())
                .collect()
        });
        let mut paths = vec![
            self.manifest_path(SIBLING),
            self.manifest_path(TARGET),
            PathBuf::from(team["agents"][SOURCE]["rollout_path"].as_str().unwrap()),
        ];
        paths.retain(|path| path.exists());
        Before {
            panes: self.panes(),
            peers: peers.into(),
            spec: fs::read_to_string(self.ws.join(".team/runtime/qa/team.spec.yaml")).unwrap(),
            files: paths
                .into_iter()
                .map(|path| {
                    let bytes = fs::read(&path).unwrap();
                    (path, bytes)
                })
                .collect(),
        }
    }

    /// The fork answered, and Pi runs in the pane that both the row and the manifest name.
    #[track_caller]
    fn assert_released(&self, out: &Output) -> Value {
        let report: Value = serde_json::from_slice(&out.stdout).unwrap_or_default();
        assert!(
            out.status.success() && report["ok"] == true && report["status"] == "forked",
            "fork refused: {out:?}"
        );
        assert_eq!(
            self.waiters(),
            Vec::<String>::new(),
            "fork answered ok:true while Pi still waits to be released"
        );
        let launched = self.ws.join(format!("{TARGET}.launched"));
        self.wait(8, "fork answered ok:true but Pi never ran", || {
            fs::read_to_string(&launched).is_ok_and(|id| report["new_session_id"] == id)
        });
        let (row, seat) = (self.row(TARGET), self.manifest(TARGET));
        assert_eq!(
            (&seat["phase"], &seat["desired"]),
            (&"ready".into(), &"running".into()),
            "the station does not know the fork: {seat}"
        );
        assert_eq!(row["status"], "running", "{row}");
        assert!(row["station_instance_id"].is_string(), "{row}");
        assert_eq!(row["station_instance_id"], seat["instance_id"]);
        for key in ["pane_id", "pane_pid", "pane_birth_identity"] {
            assert!(!row[key].is_null(), "{key}: {row}");
            assert_eq!(row[key], seat["endpoint"][key], "{key}");
        }
        report
    }

    /// The fork said no, stopped its pane and withdrew its row, spec entry and manifest.
    #[track_caller]
    fn assert_withdrawn(&self, out: &Output, before: &Before) -> String {
        let report: Value = serde_json::from_slice(&out.stdout).unwrap_or_default();
        assert!(
            out.status.code() == Some(1) && report["ok"] == false,
            "a fork that could not be released must fail; release attempted: {}; still gated: {:?}; \
             answer: {report}",
            self.signalled(),
            self.waiters()
        );
        assert_eq!(self.waiters(), Vec::<String>::new());
        assert!(self.row(TARGET).is_null(), "row left: {}", self.row(TARGET));
        assert_eq!(
            &self.before(),
            before,
            "a failed fork left something behind"
        );
        report["error"].as_str().expect("a reason").to_owned()
    }

    #[track_caller]
    fn assert_no_copy_or_role(&self, out: &Output) {
        let (copies, role) = (self.copies(), self.role_file().exists());
        assert!(
            copies.is_empty() && !role,
            "left behind: session copies {copies:?}, role file {role}; {out:?}"
        );
    }
}

// ---- Released before the answer ----

fn fork_is_released_and_answers(form: Form) {
    let rig = Rig::new(form);
    let report = rig.assert_released(&rig.fork());
    let forks = rig.forks();
    assert_eq!(forks.len(), 1, "{forks:?}");
    assert_eq!(forks[0]["outcome"], "succeeded");

    rig.send(TARGET, "fork-question");
    let copy = fs::read_to_string(report["backing_path"].as_str().unwrap()).unwrap();
    assert!(copy.contains("source-question") && copy.contains("fork-question"));
    let source = rig.row(SOURCE);
    assert_ne!(source["session_id"], report["new_session_id"]);
    let own = fs::read_to_string(source["rollout_path"].as_str().unwrap()).unwrap();
    assert!(!own.contains("fork-question"), "the source got the message");
}

#[test]
fn a_terminal_fork_is_released_before_it_reports_success() {
    fork_is_released_and_answers(TERMINAL);
}

#[test]
fn a_direct_rpc_fork_is_released_before_it_reports_success() {
    fork_is_released_and_answers(DIRECT_RPC);
}

#[test]
fn a_relayed_rpc_fork_is_released_before_it_reports_success() {
    fork_is_released_and_answers(RELAYED_RPC);
}

// ---- A failure after the spawn ----

#[test]
fn a_refused_release_withdraws_the_fork_and_frees_its_name() {
    let rig = Rig::with_sibling();
    let before = rig.before();
    rig.fault("refuse");
    let out = rig.fork();
    rig.assert_withdrawn(&out, &before);
    assert!(rig.signalled(), "the fork never tried to release Pi");
    rig.assert_no_copy_or_role(&out);
    let forks = rig.forks();
    assert_eq!(forks.len(), 1, "{forks:?}");
    assert_eq!(forks[0]["outcome"], "failed");
    assert_eq!(forks[0]["compensation"], "complete", "{}", forks[0]);

    rig.fault("");
    rig.assert_released(&rig.fork());
}

#[test]
fn a_failed_publication_withdraws_the_fork_without_releasing_pi() {
    let rig = Rig::with_sibling();
    let before = rig.before();
    rig.fault("");
    let seats = rig.manifest_path(SOURCE).parent().unwrap().to_owned();
    fs::set_permissions(&seats, fs::Permissions::from_mode(0o500)).unwrap();
    let out = rig.fork();
    fs::set_permissions(&seats, fs::Permissions::from_mode(0o700)).unwrap();
    rig.assert_withdrawn(&out, &before);
    assert!(!rig.signalled(), "Pi was released without a manifest");
    rig.assert_no_copy_or_role(&out);
}

#[test]
fn a_failure_after_pi_wrote_keeps_its_session_and_no_running_seat() {
    let rig = Rig::with_sibling();
    let before = rig.before();
    fs::write(rig.ws.join(format!("{TARGET}.record")), "").unwrap();
    rig.fault("after-record");
    let out = rig.fork();
    let error = rig.assert_withdrawn(&out, &before);
    let copies = rig.copies();
    assert_eq!(copies.len(), 1, "the written session was lost: {error}");
    let kept = copies[0].canonicalize().unwrap();
    assert!(error.contains(kept.to_str().unwrap()), "{error}");
    let text = fs::read_to_string(&kept).unwrap();
    assert!(text.contains("source-question") && text.contains("written after release"));
    assert!(rig.role_file().is_file(), "the role file was not kept");
    assert!(rig.forks().iter().all(|fork| fork["outcome"] == "failed"));
}

#[test]
fn a_failed_success_receipt_withdraws_a_fork_that_already_runs() {
    let rig = Rig::with_sibling();
    let before = rig.before();
    rig.fault("audit");
    let out = rig.fork();
    rig.assert_withdrawn(&out, &before);
    let launched = rig.ws.join(format!("{TARGET}.launched"));
    assert!(launched.exists(), "Pi was never released");
    rig.assert_no_copy_or_role(&out);

    // Pi added nothing to the conversation, so the name is free again.
    let logs = rig.ws.join(".team/logs");
    fs::remove_dir(logs.join("events.jsonl")).unwrap();
    fs::rename(logs.join("events.saved"), logs.join("events.jsonl")).unwrap();
    fs::remove_file(launched).unwrap();
    rig.fault("");
    rig.assert_released(&rig.fork());
}

#[test]
fn a_refused_release_restores_the_manifest_of_a_removed_namesake() {
    let rig = Rig::new(TERMINAL);
    // Not a Pi seat: that one would leave its own Pi directory, and the fork is refused before a spawn.
    let out = rig.launch(TARGET, "fake");
    assert!(out.status.success(), "fixture start: {out:?}");
    let out = rig.run(
        45,
        &[
            "agent",
            "remove",
            TARGET,
            "--confirm",
            "--force",
            "--from-spec",
        ],
    );
    assert!(out.status.success(), "fixture remove: {out:?}");
    assert_eq!(rig.manifest(TARGET)["phase"], "removed");
    // Removal keeps the role document; its owner deletes it to free the name.
    let role = format!(".team/start-source/qa/agents/{TARGET}.md");
    fs::remove_file(rig.ws.join(role)).unwrap();
    let before = rig.before();
    rig.fault("refuse");
    let out = rig.fork();
    rig.assert_withdrawn(&out, &before);
    assert!(rig.signalled(), "never tried to release Pi: {out:?}");
}

/// Another operation replaced the seat before the release failed: its manifest is not ours to undo.
#[test]
fn a_refused_release_leaves_a_newer_manifest_alone() {
    let rig = Rig::with_sibling();
    let panes = rig.panes();
    let manifest = rig.manifest_path(TARGET);
    let winner = "f".repeat(32);
    fs::write(
        rig.env.root().join("supersede.js"),
        format!(
            "const fs = require('node:fs'), file = {:?}, seat = JSON.parse(fs.readFileSync(file, 'utf8'));\n\
             seat.instance_id = {winner:?}; seat.generation += 1;\n\
             fs.writeFileSync(file, JSON.stringify(seat));\n",
            manifest.to_str().unwrap()
        ),
    )
    .unwrap();
    rig.fault("superseded");
    let out = rig.fork();
    let report: Value = serde_json::from_slice(&out.stdout).unwrap_or_default();
    assert!(
        out.status.code() == Some(1) && report["ok"] == false,
        "a superseded fork must fail; still gated: {:?}; answer: {report}",
        rig.waiters()
    );
    assert_eq!(rig.panes(), panes, "the fork's pane was left behind");
    assert_eq!(rig.waiters(), Vec::<String>::new());
    assert_eq!(rig.manifest(TARGET)["instance_id"], winner, "{report}");
}

// ---- Controls: these hold with and without the fix ----

/// The same fault fails an ordinary start, so the shim does reach the release.
#[test]
fn control_a_refused_release_fails_an_ordinary_start() {
    let rig = Rig::new(TERMINAL);
    let panes = rig.panes();
    rig.fault("refuse");
    let out = rig.launch(TARGET, "pi");
    assert!(!out.status.success(), "{out:?}");
    assert!(rig.signalled());
    assert_eq!(rig.panes(), panes);
    assert_eq!(rig.waiters(), Vec::<String>::new());
    assert!(rig.row(TARGET)["status"] != "running");
}

#[test]
fn control_refused_forks_spawn_nothing_and_change_nothing() {
    let rig = Rig::with_sibling();
    let out = rig.launch("helper", "fake");
    assert!(out.status.success(), "fixture start helper: {out:?}");
    let before = rig.before();
    for (source, target) in [("helper", TARGET), (SOURCE, SOURCE), (SOURCE, SIBLING)] {
        let out = rig.run(45, &["agent", "fork", source, "--as", target]);
        let report: Value = serde_json::from_slice(&out.stdout).unwrap_or_default();
        assert_eq!(out.status.code(), Some(1), "{source} as {target}: {out:?}");
        assert_eq!(report["ok"], false, "{report}");
        assert!(rig.row(TARGET).is_null());
        assert_eq!(rig.before(), before, "{source} as {target}");
        rig.assert_no_copy_or_role(&out);
    }
}
