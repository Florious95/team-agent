//! M53: register an SSH host, then run the usual commands on it with --node.
//!
//! Black-box: only the built binary runs. A scripted ssh on PATH records its arguments and runs the
//! remote command in a second HOME through its own login shell, so no real SSH setup is touched.
//! Failures are made at the connection, from the documented ready and end lines.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

const NOTE: &str = "Add --node mini to follow-up commands.";
const HEAD: &str = r#"{"node":"mini","node_note":"Add --node mini to follow-up commands.""#;
const SSH_FLAGS: [&str; 15] = ["-T", "-a", "-x", "-o", "BatchMode=yes", "-o", "ConnectTimeout=10", "-o",
    "ServerAliveInterval=15", "-o", "ServerAliveCountMax=3", "-o", "ClearAllForwardings=yes", "--", "builder@mini"];

const SSH: &str = r##"#!/usr/bin/env python3
import json, os, subprocess, sys, threading, time
root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
def text(name):
    try:
        with open(os.path.join(root, name)) as f: return f.read()
    except FileNotFoundError: return ''
args, out, mode = sys.argv[1:], sys.stdout.buffer, text('mode') or 'ok'
with open(os.path.join(root, 'ssh.log'), 'a') as f: f.write(json.dumps(args) + '\n')
nonce = args[-1].split()[-1].strip("'").encode()
def put(data): out.write(data); out.flush()
if mode == 'refuse':
    sys.stderr.write('debug line\nssh: connect to host mini port 22: Connection refused\n'); sys.exit(255)
if mode == 'silent': time.sleep(90); sys.exit(255)
if mode == 'protocol':
    with open(os.path.join(root, 'leaked'), 'ab', 0) as leaked:
        put(b'team-agent-node ready ' + nonce + b' 2 9.9.9\n')
        for data in iter(lambda: os.read(0, 4096), b''): leaked.write(data)
    sys.exit(0)
env = json.loads(text('remote-env.json'))
if mode == 'missing': env['PATH'] = '/usr/bin:/bin'
if mode == 'old': env['PATH'] = os.path.join(root, 'old') + ':/usr/bin:/bin'
if mode == 'banner': put(b'Welcome\nteam-agent-node ready ' + b'0' * 32 + b' 1 9.9.9\nno newline at end')
remote = subprocess.Popen(['/bin/sh', '-c', args[-1]], env=env, cwd=env['HOME'], stdout=subprocess.PIPE,
    stdin=subprocess.PIPE if mode == 'cut' else None)
def cut():
    remote.stdin.write(sys.stdin.buffer.read(20)); remote.stdin.close()
if mode == 'cut': threading.Thread(target=cut, daemon=True).start()
for line in iter(remote.stdout.readline, b''):
    if line.startswith(b'team-agent-node end ' + nonce):
        if mode == 'lost': remote.wait(); sys.exit(255)
        if mode == 'decoy': put(b'team-agent-node end ' + b'0' * 32 + b' 0\n')
    put(line)
code = remote.wait()
if mode == 'linger': time.sleep(60)
sys.exit(255 if mode == 'cut' else code)
"##;

struct Lab {
    root: PathBuf,
}

impl Lab {
    fn bare() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!("m53-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        for dir in ["bin", "old", "tmp", "here/home", "here/ws", "there/home/ws", "there/tmp"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        let lab = Self { root: root.canonicalize().unwrap() };
        lab.script("bin/ssh", SSH);
        lab.script("bin/login", "#!/bin/sh\n[ \"$1\" = -lc ] || exit 97\nexec /bin/sh -c \"$2\"\n");
        lab.script("old/team-agent", "#!/bin/sh\necho \"Error: Unknown command: '$1'.\" >&2\nexit 1\n");
        let env = json!({"HOME": lab.at("there/home"), "SHELL": lab.at("bin/login"), "TMPDIR": lab.at("there/tmp"),
            "PATH": format!("{}:/usr/bin:/bin", binary().parent().unwrap().display()), "LANG": "C"});
        fs::write(lab.at("remote-env.json"), env.to_string()).unwrap();
        for ws in ["here/ws", "there/home/ws"] {
            let runtime = lab.at(ws).join(".team/runtime");
            fs::create_dir_all(&runtime).unwrap();
            let state = json!({"active_team_key": "alpha", "teams": {"alpha": {"status": "alive", "agents": {"worker": {}}}}});
            fs::write(runtime.join("state.json"), state.to_string()).unwrap();
        }
        lab
    }

    /// mini is registered exactly as documented, with the remote workspace as its default.
    fn new() -> Self {
        let lab = Self::bare();
        lab.register(json!(lab.at("there/home/ws")));
        lab
    }

    fn register(&self, workspace: Value) {
        let nodes = json!({"schema_version": 1, "nodes": {"mini": {"ssh_target": "builder@mini", "workspace": workspace}}});
        fs::write(self.registry(), nodes.to_string()).unwrap();
    }

    fn at(&self, path: &str) -> PathBuf {
        self.root.join(path)
    }
    fn registry(&self) -> PathBuf {
        self.at("here/ws/.team/nodes.json")
    }
    fn mode(&self, mode: &str) {
        fs::write(self.at("mode"), mode).unwrap();
    }
    fn script(&self, path: &str, body: &str) {
        fs::write(self.at(path), body).unwrap();
        fs::set_permissions(self.at(path), fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn feed(&self, args: &[&str], input: &[u8]) -> Output {
        self.launch(args, input, &format!("{}:{}:/usr/bin:/bin", self.at("bin").display(), binary().parent().unwrap().display()))
    }
    fn launch(&self, args: &[&str], input: &[u8], path: &str) -> Output {
        let mut child = Command::new(binary()).args(args).current_dir(self.at("here/ws")).env_clear()
            .env("HOME", self.at("here/home")).env("TMPDIR", self.at("tmp")).env("LANG", "C").env("PATH", path)
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        let _ = child.stdin.take().unwrap().write_all(input);
        child.wait_with_output().unwrap()
    }
    fn run(&self, args: &[&str]) -> Output {
        self.feed(args, b"")
    }
    fn calls(&self) -> Vec<Vec<String>> {
        let log = fs::read_to_string(self.at("ssh.log")).unwrap_or_default();
        log.lines().map(|line| serde_json::from_str(line).unwrap()).collect()
    }
    /// The same command run on the remote side itself, without --node.
    fn there(&self, args: &[&str]) -> Output {
        let env: BTreeMap<String, String> = serde_json::from_slice(&fs::read(self.at("remote-env.json")).unwrap()).unwrap();
        Command::new(binary()).args(args).current_dir(self.at("there/home/ws")).env_clear().envs(env).output().unwrap()
    }
    /// (content, message_id) of every message stored for the remote worker.
    fn remote_mail(&self) -> Vec<(String, String)> {
        let out = json_of(&self.there(&["inbox", "worker", "-n", "50", "--team", "alpha", "--json"]));
        out["messages"].as_array().unwrap().iter()
            .map(|m| (m["content"].as_str().unwrap().into(), m["message_id"].as_str().unwrap().into())).collect()
    }
    /// This computer's own team state and mailboxes. The registration beside them isn't team state.
    fn local(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut files = tree(&self.at("here/ws"));
        files.retain(|path, _| !path.starts_with(self.at("here/ws/.team/nodes.json")) && !path.starts_with(self.at("here/ws/.team/nodes.lock")));
        files
    }
}

impl Drop for Lab {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn binary() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_team-agent"))
}

fn tree(at: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut files = BTreeMap::new();
    for entry in fs::read_dir(at).into_iter().flatten() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files.extend(tree(&path));
        } else {
            files.insert(path.clone(), fs::read(&path).unwrap());
        }
    }
    files
}

fn show(out: &Output) -> String {
    format!("exit {:?}\nstdout: {}\nstderr: {}", out.status.code(), String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr))
}
#[track_caller]
fn exits(out: &Output, code: i32) {
    assert_eq!(out.status.code(), Some(code), "{}", show(out));
}
#[track_caller]
fn json_of(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("one JSON document expected: {e}; {}", show(out)))
}
#[track_caller]
fn refused(out: &Output, reason: &str) -> Value {
    exits(out, 1);
    let body = json_of(out);
    assert_eq!((&body["ok"], &body["reason"]), (&json!(false), &json!(reason)), "{body}");
    for field in ["error", "action"] {
        assert!(body[field].as_str().is_some_and(|text| !text.is_empty()), "{field}: {body}");
    }
    body
}

// ---- node add, list, remove ----

#[test]
fn add_verifies_the_host_then_stores_only_its_address() {
    let lab = Lab::bare();
    let add = ["node", "add", "mini", "builder@mini", "--workspace", "~/ws", "--json"];
    let out = lab.run(&add);
    exits(&out, 0);
    let version = String::from_utf8(lab.there(&["--version"]).stdout).unwrap();
    assert_eq!(json_of(&out), json!({"ok": true, "status": "added", "node": "mini", "ssh_target": "builder@mini",
        "workspace": "~/ws", "version": version.trim().rsplit(' ').next().unwrap()}));
    let stored = fs::read(lab.registry()).unwrap();
    assert_eq!(serde_json::from_slice::<Value>(&stored).unwrap(),
        json!({"schema_version": 1, "nodes": {"mini": {"ssh_target": "builder@mini", "workspace": "~/ws"}}}));
    assert_eq!(fs::metadata(lab.registry()).unwrap().permissions().mode() & 0o777, 0o600);
    assert!(!lab.at("here/home/.ssh").exists(), "SSH settings are never written");

    let again = lab.run(&add);
    exits(&again, 0);
    assert_eq!(json_of(&again)["status"], "unchanged");
    let calls = lab.calls();
    assert_eq!(calls.len(), 2, "a repeated registration is verified again");
    let mut nonces = Vec::new();
    for call in &calls {
        assert_eq!(call[..call.len() - 1], SSH_FLAGS, "the documented ssh arguments");
        let nonce = call.last().unwrap().strip_prefix("exec \"$SHELL\" -lc 'exec team-agent __node-exec ")
            .and_then(|rest| rest.strip_suffix('\'')).unwrap_or_else(|| panic!("fixed remote command: {call:?}"));
        assert!(nonce.len() == 32 && nonce.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')), "{nonce}");
        nonces.push(nonce);
    }
    assert_ne!(nonces[0], nonces[1], "every call has a fresh nonce");

    for changed in [["node", "add", "mini", "other@mini", "--workspace", "~/ws", "--json"],
        ["node", "add", "mini", "builder@mini", "--workspace", "/elsewhere", "--json"]] {
        assert!(refused(&lab.run(&changed), "node_exists")["action"].as_str().unwrap().contains("node remove mini"));
    }
    let list = lab.run(&["node", "list", "--json"]);
    exits(&list, 0);
    assert_eq!(json_of(&list), json!({"ok": true, "nodes": [{"name": "mini", "ssh_target": "builder@mini", "workspace": "~/ws"}]}));
    assert!(refused(&lab.run(&["node", "remove", "nobody", "--json"]), "node_not_found").to_string().contains("mini"));
    assert_eq!(fs::read(lab.registry()).unwrap(), stored, "refusals and reads leave the file as it was");
    let gone = lab.run(&["node", "remove", "mini", "--json"]);
    exits(&gone, 0);
    assert_eq!(json_of(&gone)["status"], "removed");
    assert_eq!(json_of(&lab.run(&["node", "list", "--json"]))["nodes"], json!([]));
    assert_eq!(lab.calls().len(), 2, "conflict, list and remove never connect");
}

#[test]
fn unusable_names_addresses_and_paths_are_usage_errors_without_a_connection() {
    let lab = Lab::bare();
    let long = "n".repeat(65);
    let cases: Vec<Vec<&str>> = vec![vec![], vec!["rename", "mini"], vec!["add"], vec!["add", "mini"], vec!["add", "mini", "h", "extra"],
        vec!["add", ".mini", "h"], vec!["add", "a b", "h"], vec!["add", "a/b", "h"], vec!["add", "", "h"], vec!["add", &long, "h"],
        vec!["add", "mini", "-oProxyCommand=x"], vec!["add", "mini", "a b"], vec!["add", "mini", "a\tb"], vec!["add", "mini", ""],
        vec!["add", "mini", "ssh://user:secret@h"], vec!["add", "mini", "h", "--workspace", "work"],
        vec!["add", "mini", "h", "--team", "alpha"], vec!["remove"], vec!["remove", "a", "b"], vec!["list", "a"], vec!["list", "--node", "mini"]];
    for case in cases {
        let out = lab.run(&[&["node"], &case[..], &["--json"]].concat());
        assert_eq!(out.status.code(), Some(2), "{case:?}: {}", show(&out));
    }
    assert!(lab.calls().is_empty() && !lab.registry().exists());
    exits(&lab.run(&["node", "add", &long[..64], "ssh://user@h:2222", "--json"]), 0);
}

#[test]
fn a_host_that_fails_verification_is_not_registered() {
    let lab = Lab::bare();
    for (mode, reason) in [("refuse", "node_unreachable"), ("missing", "node_team_agent_missing"),
        ("old", "node_team_agent_incompatible"), ("protocol", "node_team_agent_incompatible")] {
        lab.mode(mode);
        let body = refused(&lab.run(&["node", "add", "mini", "builder@mini", "--json"]), reason);
        if mode == "refuse" {
            assert!(body["error"].as_str().unwrap().contains("Connection refused"), "{body}");
            assert!(body["action"].as_str().unwrap().contains("ssh builder@mini"), "{body}");
        }
        assert!(!lab.registry().exists(), "{mode}: nothing is stored");
    }
    assert_eq!(fs::read(lab.at("leaked")).unwrap(), b"", "no request goes to a host with another protocol");
}

#[test]
fn concurrent_registrations_are_all_kept() {
    let lab = Lab::bare();
    let names: Vec<String> = (0..8).map(|n| format!("n{n}")).collect();
    std::thread::scope(|scope| {
        for name in &names {
            let lab = &lab;
            scope.spawn(move || exits(&lab.run(&["node", "add", name, "builder@mini", "--json"]), 0));
        }
    });
    let body = json_of(&lab.run(&["node", "list", "--json"]));
    let listed: Vec<&str> = body["nodes"].as_array().unwrap().iter().map(|n| n["name"].as_str().unwrap()).collect();
    assert_eq!(listed, names, "sorted by name, none lost");
}

#[test]
fn a_damaged_registry_is_refused_and_left_alone() {
    let lab = Lab::new();
    let entry = json!({"ssh_target": "h", "workspace": null});
    for text in ["{broken".to_string(), json!({"schema_version": 2, "nodes": {}}).to_string(),
        json!({"schema_version": 1, "nodes": {}, "extra": 1}).to_string(),
        json!({"schema_version": 1, "nodes": {"mini": {"ssh_target": "-oX=y", "workspace": null}}}).to_string(),
        json!({"schema_version": 1, "nodes": {"a b": entry}}).to_string()] {
        fs::write(lab.registry(), &text).unwrap();
        for args in [&["node", "list", "--json"][..], &["node", "add", "two", "h", "--json"], &["node", "remove", "mini", "--json"],
            &["status", "--node", "mini", "--json"]] {
            assert!(refused(&lab.run(args), "node_config_invalid").to_string().contains("nodes.json"), "{args:?} on {text}");
        }
        assert_eq!(fs::read_to_string(lab.registry()).unwrap(), text);
    }
    assert!(lab.calls().is_empty());
}

// ---- running a command there ----

#[test]
fn a_remote_result_comes_back_whole_with_the_node_named_first() {
    let lab = Lab::new();
    let ws = lab.at("there/home/ws");
    let ws = ws.to_str().unwrap();
    for (args, code) in [(&["inbox", "leader", "--team", "alpha"][..], 0), (&["doctor", "--team", "nobody"], 1)] {
        let plain = [args, &["--workspace", ws]].concat();
        let wanted = lab.there(&[&plain[..], &["--json"]].concat());
        let out = lab.run(&[args, &["--node", "mini", "--json"]].concat());
        assert!(wanted.status.code() == Some(code) && wanted.stdout.starts_with(b"{\""), "FIXTURE: {}", show(&wanted));
        exits(&out, code);
        assert_eq!(String::from_utf8_lossy(&out.stdout), format!("{HEAD},{}", String::from_utf8_lossy(&wanted.stdout[1..])));

        let (wanted, out) = (lab.there(&plain), lab.run(&[args, &["--node=mini"]].concat()));
        assert_eq!((out.status.code(), &out.stdout), (wanted.status.code(), &wanted.stdout), "{}", show(&out));
        assert_eq!(String::from_utf8_lossy(&out.stderr).lines().last(), Some(NOTE), "{}", show(&out));
    }
    // Only the remote side can judge its own directory; that usage refusal keeps exit 2.
    let out = lab.run(&["inbox", "leader", "--workspace", "/m53/absent", "--node", "mini", "--json"]);
    exits(&out, 2);
    assert!(out.stdout.starts_with(HEAD.as_bytes()) && show(&out).contains("/m53/absent"), "{}", show(&out));
}

#[test]
fn banners_foreign_control_lines_and_held_pipes_do_not_confuse_the_result() {
    let lab = Lab::new();
    let args = ["doctor", "--team", "nobody", "--node", "mini"];
    let clean = lab.run(&args);
    exits(&clean, 1);
    lab.mode("banner");
    let banner = lab.run(&args);
    let shown = show(&banner);
    assert!(banner.status.code() == Some(1) && !shown.contains("Welcome") && !shown.contains("no newline"), "{shown}");
    assert!(banner.stdout.starts_with(b"\xe2\x9c\x97 L1") && !shown.contains("team-agent-node"), "only the answer is shown: {shown}");
    lab.mode("decoy");
    let decoy = lab.run(&args);
    exits(&decoy, 1);
    assert!(show(&decoy).contains(&format!("team-agent-node end {} 0", "0".repeat(32))), "business text is kept: {}", show(&decoy));
    lab.mode("linger");
    let from = Instant::now();
    exits(&lab.run(&args), 1);
    assert!(from.elapsed() < Duration::from_secs(20), "the end line completes the command, not the end of the stream");
}

#[test]
fn a_lost_answer_is_unknown_and_the_same_message_id_can_be_sent_again() {
    let lab = Lab::new();
    lab.mode("lost");
    let body = refused(&lab.run(&["send", "worker", "SECRET body", "--team", "alpha", "--node", "mini", "--json"]), "node_outcome_unknown");
    assert_eq!(lab.calls().len(), 1, "never retried by itself");
    let id = body["message_id"].as_str().unwrap_or_else(|| panic!("the message can be named: {body}"));
    assert!(body["action"].as_str().unwrap().contains("--message-id") && !body.to_string().contains("SECRET"), "{body}");
    assert_eq!(lab.remote_mail(), [("SECRET body".into(), id.into())], "the request had been carried out");
    lab.mode("ok");
    exits(&lab.run(&["send", "worker", "SECRET body", "--team", "alpha", "--message-id", id, "--node", "mini", "--json"]), 0);
    assert_eq!(lab.remote_mail().len(), 1, "sending the same message again stores nothing new");

    lab.mode("lost");
    let human = lab.run(&["stop", "worker", "--team", "alpha", "--node", "mini"]);
    exits(&human, 1);
    let shown = String::from_utf8_lossy(&human.stderr);
    for part in ["error: ", "action: ", "The outcome is unknown.", "status"] {
        assert!(shown.contains(part), "{part}: {}", show(&human));
    }
    assert!(human.stdout.is_empty(), "{}", show(&human));
}

#[test]
fn a_request_cut_short_is_not_carried_out() {
    let lab = Lab::new();
    lab.mode("cut");
    let before = tree(&lab.at("there/home/ws"));
    refused(&lab.run(&["send", "worker", "half", "--team", "alpha", "--node", "mini", "--json"]), "node_outcome_unknown");
    assert_eq!(tree(&lab.at("there/home/ws")), before);
}

#[test]
fn a_connection_that_never_gets_ready_did_nothing_here_or_there() {
    let lab = Lab::new();
    let (here, there) = (lab.local(), tree(&lab.at("there/home/ws")));
    let send = ["send", "worker", "hello", "--team", "alpha", "--node", "mini"];
    for (mode, reason) in [("refuse", "node_unreachable"), ("missing", "node_team_agent_missing"),
        ("old", "node_team_agent_incompatible"), ("protocol", "node_team_agent_incompatible"), ("silent", "node_unreachable")] {
        lab.mode(mode);
        let from = Instant::now();
        let out = lab.run(&[&send[..], &["--json"]].concat());
        refused(&out, reason);
        assert!(out.stdout.starts_with(format!("{HEAD},\"ok\":false").as_bytes()), "{}", show(&out));
        assert!(from.elapsed() < Duration::from_secs(40), "{mode}: a silent host is given up after about 20 seconds");
    }
    lab.mode("refuse");
    let human = lab.run(&send);
    exits(&human, 1);
    assert!(String::from_utf8_lossy(&human.stderr).contains("Nothing was done."), "{}", show(&human));
    // A PATH without any ssh; the system one must never be reached from here.
    refused(&lab.launch(&[&send[..], &["--json"]].concat(), b"", binary().parent().unwrap().to_str().unwrap()), "node_unreachable");
    assert_eq!((lab.local(), tree(&lab.at("there/home/ws"))), (here, there), "no fallback to the same names on this computer");
}

#[test]
fn text_comes_from_this_computer_and_paths_belong_to_the_other() {
    let lab = Lab::new();
    let body = "  \"q\" 'q' $(touch pwned) `id` \\n\n团队 ü\n\n";
    fs::write(lab.at("here/ws/task.txt"), body).unwrap();
    let here = lab.local();
    exits(&lab.run(&["send", "worker", "--file", "task.txt", "--team", "alpha", "--node", "mini", "--json"]), 0);
    exits(&lab.feed(&["send", "worker", "--stdin", "--team", "alpha", "--node", "mini", "--json"], body.as_bytes()), 0);
    let mail = lab.remote_mail();
    assert_eq!(mail.iter().map(|m| m.0.as_str()).collect::<Vec<_>>(), [body, body], "exact bytes, final newlines included");
    assert_eq!(lab.local(), here, "the worker with the same name here gets nothing");
    let sent = fs::read_to_string(lab.at("ssh.log")).unwrap();
    for private in ["pwned", "alpha", "worker", "there"] {
        assert!(!sent.contains(private), "{private} must not appear in the arguments of ssh: {sent}");
    }
    exits(&lab.run(&["inbox", "worker", "--team", "alpha", "--workspace", "~/ws", "--node", "mini", "--json"]), 0);
    let calls = lab.calls().len();
    assert_eq!(calls, 3);
    fs::create_dir_all(lab.at("here/ws/dir")).unwrap();
    for args in [&["inbox", "worker", "--workspace", "dir"][..], &["start", "--from", "dir"], &["start", "./dir"], &["restart", "./dir"], &["doctor", "dir"]] {
        let out = lab.run(&[args, &["--node", "mini", "--json"]].concat());
        exits(&out, 2);
        assert!(show(&out).contains("remote path must be absolute or start with ~/: "), "{args:?}: {}", show(&out));
    }
    exits(&lab.run(&["send", "worker", "--file", "absent.txt", "--node", "mini", "--json"]), 2);
    lab.register(Value::Null);
    let out = lab.run(&["inbox", "worker", "--node", "mini", "--json"]);
    exits(&out, 2);
    assert!(show(&out).contains("--workspace"), "{}", show(&out));
    assert_eq!(lab.calls().len(), calls, "each of these is refused before connecting");
}

#[test]
fn node_is_an_ordinary_flag_and_never_guessed_from_text() {
    let lab = Lab::new();
    for args in [&["status", "--node"][..], &["status", "--node", "mini", "--node", "mini"], &["install-skill", "--node", "mini"], &["wait", "--node", "mini"]] {
        exits(&lab.run(&[args, &["--json"]].concat()), 2);
    }
    let body = refused(&lab.run(&["status", "--node", "nobody", "--json"]), "node_not_found");
    assert_eq!(body["node"], "nobody", "{body}");
    let out = lab.run(&["send", "worker", "--team", "alpha", "--json", "--", "literal", "--node", "mini"]);
    exits(&out, 0);
    assert!(!out.stdout.starts_with(b"{\"node\""), "{}", show(&out));
    let mail = json_of(&lab.run(&["inbox", "worker", "--team", "alpha", "--json"]));
    assert_eq!(mail["messages"][0]["content"], "literal --node mini");

    let mentions = |command: &str| {
        let out = lab.run(&[command, "--help"]);
        exits(&out, 0);
        String::from_utf8(out.stdout).unwrap().contains("--node NAME")
    };
    for command in ["start", "stop", "restart", "team", "agent", "send", "schedule", "status", "inbox", "locate", "leaders", "doctor",
        "approvals", "profile", "claim-leader", "models", "migrate", "add-agent", "start-agent", "stop-agent", "reset-agent",
        "clone-agent", "fork-agent", "remove-agent"] {
        assert!(mentions(command), "{command} --help must offer --node NAME");
    }
    for command in ["route", "leader-role", "install-skill", "pi", "codex", "claude"] {
        assert!(!mentions(command), "{command} does not take --node");
    }
    exits(&lab.run(&["status", "--node", "nobody", "--help"]), 0);
    assert!(lab.calls().is_empty(), "none of these connects");
}

/// Control: passes before the feature exists and must keep passing.
#[test]
fn without_the_flag_answers_are_unchanged_even_when_a_node_is_registered() {
    let lab = Lab::new();
    let out = lab.run(&["inbox", "leader", "--team", "alpha", "--json"]);
    exits(&out, 0);
    assert_eq!(String::from_utf8_lossy(&out.stdout), "{\"messages\":[],\"recipient\":\"leader\"}\n");
    assert!(out.stderr.is_empty(), "{}", show(&out));
    let sent = json_of(&lab.run(&["send", "worker", "local", "--team", "alpha", "--json"]));
    assert_eq!((&sent["ok"], &sent["status"]), (&json!(true), &json!("stored")), "{sent}");
    assert!(["node", "node_note", "reply_command"].iter().all(|key| sent.get(key).is_none()), "{sent}");
    assert!(lab.calls().is_empty() && lab.remote_mail().is_empty());
}
