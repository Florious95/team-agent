#![cfg(unix)]
//! Raw `team-agent send --socket S --pane T` reaches its pane with no team record and no
//! caller identity (wiki `cli:commands/a-raw-pane-send-always-reaches-its-pane-without-any-team-prerequisite`).
//! Real-tmux cases drive a private server and a raw-mode receiver; synthetic cases put a
//! recording `tmux` first on PATH so each key and paste is observable and deterministic.

#[path = "support/proc_guard.rs"]
mod proc_guard;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::Value;

const TRUST: &str = "Accessing workspace:\nQuick safety check: Is this a project you created or one you trust?\nYes, I trust this folder\n❯ No, exit\nEnter to confirm · Esc to cancel";

/// Raw-mode receiver: records one `turn` per carriage return with the bytes typed or
/// bracket-pasted since the previous one. It never echoes, so the screen keeps its banner.
const RECEIVER: &str = r#"import json, os, signal, sys, tty
from pathlib import Path
signal.alarm(110)
root = Path(sys.argv[1])
banner = (root / "banner").read_text() if (root / "banner").exists() else ""
tty.setraw(0)
if banner:
    os.write(1, banner.replace("\n", "\r\n").encode())
os.write(1, b"\x1b[?2004h")
START, END = b"\x1b[200~", b"\x1b[201~"
log = (root / "events.jsonl").open("a", buffering=1)
(root / "ready").touch()
buf, draft, pasting = b"", b"", False
while True:
    chunk = os.read(0, 65536)
    if not chunk:
        break
    buf += chunk
    while buf:
        if pasting:
            end = buf.find(END)
            if end < 0:
                break
            draft += buf[:end]
            buf, pasting = buf[end + len(END):], False
        elif buf.startswith(START):
            buf, pasting = buf[len(START):], True
        elif buf[:1] == b"\x1b" and START.startswith(buf):
            break
        elif buf[:1] == b"\r":
            log.write(json.dumps({"turn": draft.decode("utf-8", "replace")}, ensure_ascii=False) + "\n")
            draft, buf = b"", buf[1:]
        else:
            draft, buf = draft + buf[:1], buf[1:]
"#;

/// Recording stand-in for `tmux`. It answers formats by substitution, keeps a synthetic
/// Claude-style composer in `composer`, and logs every argv to `trace.jsonl`.
const FAKE_TMUX: &str = r#"#!/usr/bin/env python3
import json, os, pathlib, re, sys
root = pathlib.Path(os.environ['RAW_FAKE_ROOT'])
args = sys.argv[1:]
rest = args[2:] if args and args[0] in ('-S', '-L') else args
action = rest[0] if rest else ''
with (root / 'trace.jsonl').open('a') as log:
    log.write(json.dumps(rest) + '\n')
env = os.environ.get
composer_file = root / 'composer'
composer = composer_file.read_text() if composer_file.exists() else ''
values = {
    'pane_in_mode': env('RAW_FAKE_MODE', '0'),
    'pane_current_command': env('RAW_FAKE_CMD', 'python3'),
    'pane_id': '%7', 'pane_dead': '0', 'pane_pid': '1', 'pid': '2',
    'socket_path': str(root / 'fake.sock'),
}
if action == 'display-message':
    print(re.sub(r'#\{([^}]*)\}', lambda m: values.get(m.group(1), ''), rest[-1]))
elif action == 'capture-pane':
    rule = '─' * 40
    print(rule + '\n❯\u00a0' + composer + '\n' + rule)
elif action == 'load-buffer':
    data = sys.stdin.buffer.read()
    if env('RAW_FAKE_FAIL_LOAD') == '1':
        sys.stderr.write('load-buffer refused\n'); sys.exit(1)
    (root / 'buffer').write_bytes(data)
elif action == 'paste-buffer':
    pasted = (root / 'buffer').read_text() if (root / 'buffer').exists() else ''
    composer_file.write_text(composer + pasted.rstrip('\n'))
elif action == 'send-keys':
    if '-X' in rest:
        if env('RAW_FAKE_CANCEL_FAIL') == '1':
            sys.stderr.write('cancel refused\n'); sys.exit(1)
    elif '-l' in rest:
        composer_file.write_text(composer + rest[-1])
    else:
        for token in rest:
            if token == 'Enter':
                count_file = root / 'enters'
                count = int(count_file.read_text()) + 1 if count_file.exists() else 1
                count_file.write_text(str(count))
                if not (env('RAW_FAKE_STICKY') == '1' and count == 1):
                    composer_file.write_text('')
"#;

fn unique_root(tag: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let root = std::env::temp_dir().join(format!(
        "ta-raw-{tag}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(root.join("home")).unwrap();
    fs::create_dir_all(root.join("nowhere")).unwrap();
    root
}

/// A hermetic CLI child: no TMUX/TEAM_AGENT_* identity is inherited from the test.
fn hermetic(root: &Path, cwd: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_team-agent"));
    command
        .args(args)
        .env_clear()
        .env("HOME", root.join("home"))
        .current_dir(cwd);
    for key in ["PATH", "LANG", "LC_ALL", "LC_CTYPE", "TMPDIR"] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    command
}

fn json_out(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("stdout is not JSON ({error}): {}", diagnostic(output)))
}

fn diagnostic(output: &Output) -> String {
    format!(
        "exit={:?}\nstdout={}\nstderr={}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn wait_until(budget: Duration, mut done: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + budget;
    while !done() {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    true
}

struct Real {
    root: PathBuf,
    socket: String,
    pane: String,
    tmux_root: proc_guard::TmuxRoot,
}

impl Drop for Real {
    fn drop(&mut self) {
        let _ = Command::new("tmux")
            .args(["-S", &self.socket, "kill-server"])
            .output();
        self.tmux_root.close();
        let _ = fs::remove_dir_all(&self.root);
    }
}

impl Real {
    fn new(banner: Option<&str>) -> Self {
        let root = unique_root("real");
        if let Some(banner) = banner {
            fs::write(root.join("banner"), banner).unwrap();
        }
        fs::write(root.join("receiver.py"), RECEIVER).unwrap();
        let tmux_root = proc_guard::TmuxRoot::new();
        let socket = tmux_root
            .path()
            .join("r.sock")
            .to_string_lossy()
            .into_owned();
        let mut server = Command::new("tmux");
        server.env_clear().env("HOME", root.join("home"));
        for key in ["PATH", "LANG", "LC_ALL", "LC_CTYPE", "TMPDIR"] {
            if let Some(value) = std::env::var_os(key) {
                server.env(key, value);
            }
        }
        tmux_root.configure(&mut server);
        let output = server
            .args([
                "-S",
                &socket,
                "-f",
                "/dev/null",
                "new-session",
                "-d",
                "-x",
                "120",
                "-y",
                "40",
                "-P",
                "-F",
                "#{pane_id}",
                "-s",
                "raw",
            ])
            .arg(format!(
                "python3 -I '{}' '{}'",
                root.join("receiver.py").display(),
                root.display()
            ))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let pane = String::from_utf8(output.stdout).unwrap().trim().to_string();
        let fixture = Self {
            root,
            socket,
            pane,
            tmux_root,
        };
        assert!(
            wait_until(Duration::from_secs(10), || fixture
                .root
                .join("ready")
                .exists()),
            "receiver never became ready"
        );
        fixture
    }

    fn tmux(&self, args: &[&str]) -> String {
        let output = Command::new("tmux")
            .args(["-S", &self.socket])
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "tmux {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    fn cli(&self, cwd: &Path, args: &[&str]) -> Output {
        let mut command = hermetic(&self.root, cwd, args);
        self.tmux_root.configure(&mut command);
        command.output().unwrap()
    }

    fn raw(&self, extra: &[String]) -> Vec<String> {
        let mut args = vec!["send".to_string(), "--socket".into(), self.socket.clone()];
        args.extend(extra.iter().cloned());
        args
    }

    /// Turns the receiver recorded, after letting any late key settle.
    fn turns(&self, expected: usize) -> Vec<String> {
        let read = || -> Vec<String> {
            fs::read_to_string(self.root.join("events.jsonl"))
                .unwrap_or_default()
                .lines()
                .map(|line| {
                    serde_json::from_str::<Value>(line).unwrap()["turn"]
                        .as_str()
                        .unwrap()
                        .to_string()
                })
                .collect()
        };
        wait_until(Duration::from_secs(5), || read().len() >= expected);
        std::thread::sleep(Duration::from_millis(400));
        read()
    }

    /// Run a shell script inside a new window of `session`, so the CLI's real process
    /// ancestry is that pane; returns (exit code, stdout, stderr).
    fn run_in_window(&self, session: &str, script: &str) -> (String, String, String) {
        let run = self.root.join(format!("run-{session}.sh"));
        fs::write(&run, script).unwrap();
        self.tmux(&[
            "new-window",
            "-d",
            "-t",
            session,
            &format!("sh '{}'", run.display()),
        ]);
        let code = self.root.join("code");
        assert!(
            wait_until(Duration::from_secs(30), || code.exists()),
            "in-pane send never finished"
        );
        std::thread::sleep(Duration::from_millis(100));
        (
            fs::read_to_string(code).unwrap().trim().to_string(),
            fs::read_to_string(self.root.join("out")).unwrap_or_default(),
            fs::read_to_string(self.root.join("err")).unwrap_or_default(),
        )
    }
}

fn args(owned: &[String]) -> Vec<&str> {
    owned.iter().map(String::as_str).collect()
}

fn assert_sent(output: &Output, pane: &str) -> Value {
    assert_eq!(output.status.code(), Some(0), "{}", diagnostic(output));
    let receipt = json_out(output);
    assert_eq!(receipt["ok"], true, "{receipt}");
    assert_eq!(receipt["status"], "sent", "{receipt}");
    assert_eq!(receipt["pane_id"], pane, "{receipt}");
    receipt
}

// ---------------------------------------------------------------------------------------
// No team record and no caller identity (R3 exempt, R4 deleted)
// ---------------------------------------------------------------------------------------

#[test]
fn orphaned_caller_with_a_foreign_tmux_pane_still_delivers() {
    let fixture = Real::new(None);
    let foreign = fixture.tmux(&[
        "new-window",
        "-d",
        "-P",
        "-F",
        "#{pane_id}",
        "-t",
        "raw",
        "sleep 100",
    ]);
    let cwd = fixture.root.join("nowhere");
    let bin = env!("CARGO_BIN_EXE_team-agent");
    // The subshell exits at once, so the CLI is re-parented (ppid=1) while still
    // inheriting TMUX/TMUX_PANE that name a pane it does not run under.
    let script = format!(
        "( '{bin}' send --socket '{s}' --pane '{p}' --dialect enter 'orphan hello' --json > '{r}/out' 2> '{r}/err'; echo $? > '{r}/code' ) &",
        s = fixture.socket, p = fixture.pane, r = fixture.root.display()
    );
    let mut shell = Command::new("sh");
    shell
        .args(["-c", &script])
        .env_clear()
        .env("HOME", fixture.root.join("home"))
        .current_dir(&cwd);
    for key in ["PATH", "LANG", "LC_ALL", "LC_CTYPE", "TMPDIR"] {
        if let Some(value) = std::env::var_os(key) {
            shell.env(key, value);
        }
    }
    shell
        .env("TMUX", format!("{},1,0", fixture.socket))
        .env("TMUX_PANE", &foreign);
    fixture.tmux_root.configure(&mut shell);
    assert!(shell.status().unwrap().success());
    let code = fixture.root.join("code");
    assert!(
        wait_until(Duration::from_secs(30), || code.exists()),
        "orphaned send never finished"
    );
    std::thread::sleep(Duration::from_millis(100));
    let out = fs::read_to_string(fixture.root.join("out")).unwrap_or_default();
    let err = fs::read_to_string(fixture.root.join("err")).unwrap_or_default();
    let exit = fs::read_to_string(code).unwrap();
    assert!(
        !out.contains("invalid_caller_tuple") && !err.contains("invalid_caller_tuple"),
        "raw send must not check the caller tuple: {out}{err}"
    );
    assert_eq!(exit.trim(), "0", "out={out} err={err}");
    let receipt: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(receipt["ok"], true, "{receipt}");
    assert_eq!(receipt["pane_id"], fixture.pane.as_str(), "{receipt}");
    assert_eq!(fixture.turns(1), vec!["orphan hello"]);
}

#[test]
fn unreadable_team_state_in_the_calling_directory_is_never_read() {
    let fixture = Real::new(None);
    let cwd = fixture.root.join("ws");
    fs::create_dir_all(cwd.join(".team/runtime")).unwrap();
    fs::write(cwd.join(".team/runtime/state.json"), b"{ this is not json").unwrap();
    let raw = fixture.raw(&[
        "--pane".into(),
        fixture.pane.clone(),
        "--dialect".into(),
        "enter".into(),
        "state hello".into(),
        "--json".into(),
    ]);
    let output = fixture.cli(&cwd, &args(&raw));
    assert!(
        !diagnostic(&output).contains("invalid_caller_tuple"),
        "{}",
        diagnostic(&output)
    );
    assert_sent(&output, &fixture.pane);
    assert_eq!(fixture.turns(1), vec!["state hello"]);
    assert_eq!(
        fs::read(cwd.join(".team/runtime/state.json")).unwrap(),
        b"{ this is not json",
        "raw send must not touch team state"
    );
}

#[test]
fn a_worker_session_of_another_workspace_may_raw_send() {
    let fixture = Real::new(None);
    let other = fixture.root.join("other-workspace");
    fs::create_dir_all(&other).unwrap();
    fixture.tmux(&["new-session", "-d", "-s", "member", "sleep 100"]);
    for (key, value) in [
        ("@team_agent_owner_workspace", other.to_str().unwrap()),
        ("@team_agent_owner_team", "alpha"),
        ("@team_agent_owner_generation", "1"),
    ] {
        fixture.tmux(&["set-option", "-t", "member", key, value]);
    }
    let script = format!(
        "cd '{cwd}' && '{bin}' send --socket '{s}' --pane '{p}' --dialect enter 'member hello' --json > '{r}/out' 2> '{r}/err'; echo $? > '{r}/code'\n",
        cwd = fixture.root.join("nowhere").display(),
        bin = env!("CARGO_BIN_EXE_team-agent"),
        s = fixture.socket, p = fixture.pane, r = fixture.root.display()
    );
    let (code, out, err) = fixture.run_in_window("member", &script);
    assert!(
        !out.contains("peer_not_in_scope") && !err.contains("peer_not_in_scope"),
        "raw send must not require an operator: {out}{err}"
    );
    assert_eq!(code, "0", "out={out} err={err}");
    assert_eq!(fixture.turns(1), vec!["member hello"]);
}

// ---------------------------------------------------------------------------------------
// Relaxed inputs (R1 dialect optional, D1 any target, D3 ESC, D5 exited provider)
// ---------------------------------------------------------------------------------------

#[test]
fn dialect_is_optional_and_an_unknown_program_gets_one_enter() {
    let fixture = Real::new(None);
    let raw = fixture.raw(&[
        "--pane".into(),
        fixture.pane.clone(),
        "no dialect".into(),
        "--detail".into(),
        "--json".into(),
    ]);
    let output = fixture.cli(&fixture.root.join("nowhere"), &args(&raw));
    let receipt = assert_sent(&output, &fixture.pane);
    assert_eq!(receipt["delivery"], "physical", "{receipt}");
    assert!(receipt["accepted"].is_null(), "{receipt}");
    assert_eq!(receipt["dialect"], "enter", "{receipt}");
    assert_eq!(receipt["submit"], "paste", "{receipt}");
    assert_eq!(receipt["extra_enter"], false, "{receipt}");
    assert!(receipt.get("message_id").is_none(), "{receipt}");
    assert_eq!(fixture.turns(1), vec!["no dialect"]);
}

#[test]
fn brief_receipt_is_ok_status_and_pane_id_only() {
    let fixture = Real::new(None);
    let raw = fixture.raw(&[
        "--pane".into(),
        fixture.pane.clone(),
        "--dialect".into(),
        "enter".into(),
        "brief".into(),
        "--json".into(),
    ]);
    let output = fixture.cli(&fixture.root.join("nowhere"), &args(&raw));
    let receipt = assert_sent(&output, &fixture.pane);
    let mut keys: Vec<_> = receipt.as_object().unwrap().keys().cloned().collect();
    keys.sort();
    assert_eq!(keys, ["ok", "pane_id", "status"], "{receipt}");
    assert!(
        !fixture.root.join("nowhere/.team").exists(),
        "raw send must not create team state"
    );
}

#[test]
fn any_tmux_target_is_resolved_once_and_reported_as_its_pane_id() {
    let fixture = Real::new(None);
    let raw = fixture.raw(&[
        "--pane".into(),
        "raw:0.0".into(),
        "--dialect".into(),
        "enter".into(),
        "target hello".into(),
        "--json".into(),
    ]);
    let output = fixture.cli(&fixture.root.join("nowhere"), &args(&raw));
    assert_sent(&output, &fixture.pane);
    assert_eq!(fixture.turns(1), vec!["target hello"]);
}

#[test]
fn escape_bytes_are_neutralised_and_reported() {
    let fixture = Real::new(None);
    let raw = fixture.raw(&[
        "--pane".into(),
        fixture.pane.clone(),
        "--dialect".into(),
        "enter".into(),
        "a\u{1b}[31mred".into(),
        "--json".into(),
    ]);
    let output = fixture.cli(&fixture.root.join("nowhere"), &args(&raw));
    let receipt = assert_sent(&output, &fixture.pane);
    assert_eq!(
        receipt["warnings"],
        serde_json::json!(["control_bytes_neutralized"]),
        "{receipt}"
    );
    assert_eq!(fixture.turns(1), vec!["a\u{241b}[31mred"]);
}

#[test]
fn a_pane_whose_provider_exited_still_receives_with_a_warning() {
    let fixture = Real::new(None);
    fixture.tmux(&[
        "set-option",
        "-p",
        "-t",
        &fixture.pane,
        "@team-agent-provider-exit-status",
        "0",
    ]);
    let raw = fixture.raw(&[
        "--pane".into(),
        fixture.pane.clone(),
        "--dialect".into(),
        "enter".into(),
        "after exit".into(),
        "--json".into(),
    ]);
    let output = fixture.cli(&fixture.root.join("nowhere"), &args(&raw));
    let receipt = assert_sent(&output, &fixture.pane);
    assert_eq!(
        receipt["warnings"],
        serde_json::json!(["provider_exited"]),
        "{receipt}"
    );
    assert_eq!(fixture.turns(1), vec!["after exit"]);
}

// ---------------------------------------------------------------------------------------
// Kept guards (R2, D2, D4, D8) and the --pane-only refusal string
// ---------------------------------------------------------------------------------------

#[test]
fn usage_errors_stay_exit_two_and_type_nothing() {
    let fixture = Real::new(None);
    let cwd = fixture.root.join("nowhere");
    let cases: [(Vec<String>, &str); 5] = [
        (
            fixture.raw(&["missing pane".into(), "--json".into()]),
            "raw send requires --pane",
        ),
        (
            vec![
                "send".into(),
                "--pane".into(),
                fixture.pane.clone(),
                "--dialect".into(),
                "enter".into(),
                "missing socket".into(),
                "--json".into(),
            ],
            "raw send requires --socket",
        ),
        (
            fixture.raw(&[
                "--pane".into(),
                fixture.pane.clone(),
                "--dialect".into(),
                "enter".into(),
                "--mailbox".into(),
                "mixed".into(),
                "--json".into(),
            ]),
            "raw send cannot be combined with semantic addressing or --mailbox",
        ),
        (
            fixture.raw(&[
                "--pane".into(),
                fixture.pane.clone(),
                "--dialect".into(),
                "enter".into(),
                "".into(),
                "--json".into(),
            ]),
            "Text must be nonempty UTF-8 without NUL",
        ),
        (
            vec![
                "send".into(),
                "--pane".into(),
                fixture.pane.clone(),
                "pane only".into(),
                "--json".into(),
            ],
            "raw pane delivery requires --socket",
        ),
    ];
    for (argv, expected) in &cases {
        let output = fixture.cli(&cwd, &args(argv));
        assert_eq!(
            output.status.code(),
            Some(2),
            "{argv:?}\n{}",
            diagnostic(&output)
        );
        assert!(
            diagnostic(&output).contains(expected),
            "{argv:?}\n{}",
            diagnostic(&output)
        );
    }
    // The --pane-only refusal no longer asks for --dialect.
    let output = fixture.cli(&cwd, &args(&cases[4].0));
    assert_eq!(
        json_out(&output)["error"],
        "usage error: raw pane delivery requires --socket",
        "{}",
        diagnostic(&output)
    );
    assert!(
        fixture.turns(0).is_empty(),
        "usage errors must type nothing"
    );
}

#[test]
fn a_missing_pane_and_a_trust_dialog_fail_with_exit_one() {
    let missing = Real::new(None);
    let raw = missing.raw(&[
        "--pane".into(),
        "%999".into(),
        "--dialect".into(),
        "enter".into(),
        "gone".into(),
        "--json".into(),
    ]);
    let output = missing.cli(&missing.root.join("nowhere"), &args(&raw));
    assert_eq!(output.status.code(), Some(1), "{}", diagnostic(&output));
    assert_eq!(json_out(&output)["ok"], false, "{}", diagnostic(&output));
    assert!(missing.turns(0).is_empty());

    let trust = Real::new(Some(TRUST));
    let raw = trust.raw(&[
        "--pane".into(),
        trust.pane.clone(),
        "--dialect".into(),
        "claude".into(),
        "trust".into(),
        "--json".into(),
    ]);
    let output = trust.cli(&trust.root.join("nowhere"), &args(&raw));
    assert_eq!(output.status.code(), Some(1), "{}", diagnostic(&output));
    assert!(
        diagnostic(&output).contains("non_composer"),
        "{}",
        diagnostic(&output)
    );
    assert!(
        trust.turns(0).is_empty(),
        "nothing may be typed onto a trust dialog"
    );
}

// ---------------------------------------------------------------------------------------
// Synthetic tmux: dialect inference, submit fallbacks (R5), copy-mode relaxation (D9, D11)
// ---------------------------------------------------------------------------------------

struct Fake(PathBuf);

impl Drop for Fake {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

impl Fake {
    fn new() -> Self {
        let root = unique_root("fake");
        fs::create_dir_all(root.join("bin")).unwrap();
        let wrapper = root.join("bin/tmux");
        fs::write(&wrapper, FAKE_TMUX).unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
        Self(root)
    }

    fn send(&self, env: &[(&str, &str)], extra: &[&str]) -> Output {
        let socket = self.0.join("fake.sock");
        let mut argv = vec!["send", "--socket", socket.to_str().unwrap(), "--pane", "%7"];
        argv.extend_from_slice(extra);
        argv.extend_from_slice(&["--detail", "--json"]);
        let mut command = hermetic(&self.0, &self.0.join("nowhere"), &argv);
        let path = std::env::join_paths(
            std::iter::once(self.0.join("bin"))
                .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
        )
        .unwrap();
        command.env("PATH", path).env("RAW_FAKE_ROOT", &self.0);
        for (key, value) in env {
            command.env(key, value);
        }
        command.output().unwrap()
    }

    fn trace(&self) -> Vec<Vec<String>> {
        fs::read_to_string(self.0.join("trace.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn count(&self, action: &str) -> usize {
        self.trace()
            .iter()
            .filter(|argv| argv.first().map(String::as_str) == Some(action))
            .count()
    }

    fn enters(&self) -> usize {
        self.trace()
            .iter()
            .filter(|argv| {
                argv.first().map(String::as_str) == Some("send-keys")
                    && !argv.iter().any(|a| a == "-l")
            })
            .map(|argv| argv.iter().filter(|a| *a == "Enter").count())
            .sum()
    }

    fn literal_typed(&self) -> Vec<String> {
        self.trace()
            .into_iter()
            .filter(|argv| {
                argv.first().map(String::as_str) == Some("send-keys")
                    && argv.iter().any(|a| a == "-l")
            })
            .map(|argv| argv.last().cloned().unwrap_or_default())
            .collect()
    }
}

#[test]
fn the_panes_running_command_selects_the_dialect_when_none_is_given() {
    let fake = Fake::new();
    let output = fake.send(&[("RAW_FAKE_CMD", "codex")], &["inferred"]);
    let receipt = assert_sent(&output, "%7");
    assert_eq!(receipt["dialect"], "codex", "{receipt}");
    assert_eq!(fake.count("paste-buffer"), 1, "{:?}", fake.trace());
    assert_eq!(fake.enters(), 1, "{:?}", fake.trace());
}

#[test]
fn a_staging_failure_before_any_effect_falls_back_to_literal_typing() {
    let fake = Fake::new();
    let output = fake.send(
        &[("RAW_FAKE_FAIL_LOAD", "1")],
        &["--dialect", "enter", "typed hello"],
    );
    let receipt = assert_sent(&output, "%7");
    assert_eq!(receipt["submit"], "typed", "{receipt}");
    assert_eq!(fake.count("paste-buffer"), 0, "{:?}", fake.trace());
    assert_eq!(
        fake.literal_typed().concat(),
        "typed hello",
        "{:?}",
        fake.trace()
    );
    assert_eq!(fake.enters(), 1, "{:?}", fake.trace());
}

#[test]
fn an_unobservable_copy_mode_does_not_withhold_delivery() {
    let fake = Fake::new();
    let output = fake.send(
        &[("RAW_FAKE_MODE", "?")],
        &["--dialect", "enter", "mode hello"],
    );
    assert_sent(&output, "%7");
    assert_eq!(fake.count("paste-buffer"), 1, "{:?}", fake.trace());
    assert_eq!(fake.enters(), 1, "{:?}", fake.trace());
}

#[test]
fn a_failed_copy_mode_cancel_after_paste_still_submits() {
    let fake = Fake::new();
    let output = fake.send(
        &[("RAW_FAKE_MODE", "1"), ("RAW_FAKE_CANCEL_FAIL", "1")],
        &["--dialect", "enter", "cancel hello"],
    );
    assert_sent(&output, "%7");
    assert_eq!(fake.count("paste-buffer"), 1, "{:?}", fake.trace());
    assert_eq!(fake.enters(), 1, "{:?}", fake.trace());
}

#[test]
fn text_still_in_the_composer_gets_exactly_one_extra_enter() {
    use team_agent_contract::{
        contract::delivery::InputSurface, providers::claude::interaction::inspect_legacy_composer,
    };
    let rule = "\u{2500}".repeat(40);
    assert_eq!(
        inspect_legacy_composer(&format!("{rule}\n\u{276f}\u{00a0}sticky hello\n{rule}")),
        Some((InputSurface::ComposerContainsPaste, "sticky hello".into())),
        "fixture precondition: the synthetic composer must be readable"
    );
    let fake = Fake::new();
    let output = fake.send(
        &[("RAW_FAKE_STICKY", "1")],
        &["--dialect", "claude", "sticky hello"],
    );
    let receipt = assert_sent(&output, "%7");
    assert_eq!(receipt["extra_enter"], true, "{receipt}");
    assert_eq!(
        fake.count("paste-buffer"),
        1,
        "never retype: {:?}",
        fake.trace()
    );
    assert!(
        fake.literal_typed().is_empty(),
        "never retype: {:?}",
        fake.trace()
    );
    assert_eq!(fake.enters(), 2, "{:?}", fake.trace());
}

#[test]
fn a_submitted_turn_gets_no_extra_enter() {
    let fake = Fake::new();
    let output = fake.send(&[], &["--dialect", "claude", "plain hello"]);
    let receipt = assert_sent(&output, "%7");
    assert_eq!(receipt["extra_enter"], false, "{receipt}");
    assert_eq!(receipt["submit"], "paste", "{receipt}");
    assert_eq!(fake.enters(), 1, "{:?}", fake.trace());
}
