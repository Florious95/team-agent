#![allow(dead_code)]
//! Two computers for the M54 reply contracts. "Desk" is the leader's computer: a real terminal leader, the
//! built binary, and a scripted ssh that speaks the documented lines. "Host" is the other computer: the
//! built binary answers framed requests written here. Neither looks at private return records.
use super::hermetic::{fixture_tmux_binary, HermeticTestEnv};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Output, Stdio};
use std::sync::mpsc::{channel, Receiver};
use std::time::{Duration, Instant};

pub const NONCE: &str = "0123456789abcdef0123456789abcdef";
pub const START: [&str; 7] = ["--team", "alpha", "--provider", "fake", "--bypass", "false", "--json"];

/// The scripted other computer. far.json says how it behaves; calls.jsonl is what it saw.
const FAR: &str = r#"#!/usr/bin/env python3
import json, os, select, subprocess, sys, time
root = os.path.dirname(os.path.abspath(__file__))
out, args = sys.stdout.buffer, sys.argv[1:]
def cfg():
    try:
        with open(root + '/far.json') as f: return json.load(f)
    except FileNotFoundError: return {'down': True}
def note(kind, **row):
    row = dict(row, kind=kind, pid=os.getpid(), parent=os.getppid())
    with open(root + '/calls.jsonl', 'a') as f: f.write(json.dumps(row) + '\n')
def put(data): out.write(data); out.flush()
far = cfg()
if far.get('down'):
    note('down'); sys.stderr.write('ssh: connect to host mini port 22: Connection refused\n'); sys.exit(255)
if 'pass' in far:
    note('pass', args=args); os.chdir(far['pass']['HOME'])
    os.execve('/bin/sh', ['/bin/sh', '-c', args[-1]], far['pass'])
nonce = args[-1].split()[-1].strip("'").encode()
put(b'team-agent-node ready ' + nonce + b' 1 9.9.9\n')
stdin = open(0, 'rb', 0, closefd=False)
line = stdin.readline()
if not line: sys.exit(0)
head = json.loads(line)
ret, argv = head.get('return') or {}, head['argv']
note('call', args=args, head=head, hold=bool(ret.get('hold')))
def done(body, code=0):
    data = body if isinstance(body, bytes) else json.dumps(body).encode()
    put(data + b'\nteam-agent-node end ' + nonce + b' %d\n' % code); sys.exit(0)
if not ret.get('hold'):
    scope = far.get('scope') if ret else None
    if scope: put(b'team-agent-node scope ' + nonce + b' ' + json.dumps(scope).encode() + b'\n')
    if 'stop' in argv and far.get('stop_ends'):
        far['active'] = False
        with open(root + '/far.next', 'w') as f: json.dump(far, f)
        os.replace(root + '/far.next', root + '/far.json')
    if far.get('lost'): sys.exit(255)
    body = {'ok': True, 'status': 'actions_completed'}
    if not (scope and scope['status'] == 'ready') and not far.get('no_command'):
        body['reply_command'] = 'team-agent inbox leader --node mini --workspace /far/ws --team alpha --after 0 --wait 600 --json'
    done(body)
if far.get('holder') and ret['holder'] != far['holder']: done({'ok': False, 'reason': 'return_not_held'})
after, limit = argv[argv.index('--after') + 1], int(argv[argv.index('--limit') + 1])
until = time.time() + 15
while time.time() < until:
    if select.select([0], [], [], 0)[0] and not os.read(0, 1): note('closed'); sys.exit(255)
    far = cfg()
    if far.get('down'): sys.exit(255)
    if far.get('stuck'): until = time.time() + 15
    elif 'raw' in far: break
    else:
        rows = far['mail']
        at = next((i + 1 for i, row in enumerate(rows) if row['cursor'] == after), 0)
        if rows[at:] or not far['active']: break
    time.sleep(0.05)
if far.get('raw') == 'endless':
    note('endless', limit=limit)
    put(b'{"ok": true, "pad": "')
    try:
        for _ in range(40): put(b'x' * (1 << 20))
        note('drained')
    except BrokenPipeError: pass
    os._exit(255)
if 'raw' in far: done(far['raw'].encode(), far.get('code', 0))
rows = far['mail']
at = next((i + 1 for i, row in enumerate(rows) if row['cursor'] == after), 0)
page = rows[at:at + limit]
note('page', count=len(page))
done({'ok': True, 'team': 'alpha', 'cursor': page[-1]['cursor'] if page else after,
    'active': far['active'] or at + len(page) < len(rows), 'messages': page})
"#;

pub fn binary() -> &'static str {
    env!("CARGO_BIN_EXE_team-agent")
}
pub fn show(out: &Output) -> String {
    format!("exit {:?}\nstdout: {}\nstderr: {}", out.status.code(), String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr))
}
#[track_caller]
pub fn body(out: &Output, code: i32) -> Value {
    assert_eq!(out.status.code(), Some(code), "{}", show(out));
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("one JSON document expected: {e}; {}", show(out)))
}
#[track_caller]
pub fn until(seconds: u64, what: &str, mut ready: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(seconds);
    while !ready() {
        assert!(Instant::now() < end, "not within {seconds} s: {what}");
        std::thread::sleep(Duration::from_millis(100));
    }
}
pub fn alive(pid: u64) -> bool {
    let out = Command::new("/bin/ps").args(["-o", "stat=", "-p", &pid.to_string()]).output().unwrap();
    let stat = String::from_utf8_lossy(&out.stdout).trim().to_string();
    !stat.is_empty() && !stat.starts_with('Z')
}
pub fn script(path: &Path, text: &str) {
    fs::write(path, text).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}
/// A documented cursor shape; its value means nothing here.
pub fn cursor(n: usize) -> String {
    format!("ic1_{n:032x}")
}
pub fn mail(n: usize, content: &str) -> Value {
    json!({"cursor": cursor(n), "message_id": format!("far-{n}"), "sender": "worker", "kind": "message",
        "content": content, "envelope": null, "presentation": null})
}
pub fn ready(after: &str) -> Value {
    json!({"status": "ready", "workspace": "/far/ws", "team": "alpha", "after": after})
}

fn own_coordinator(host: &HermeticTestEnv, ws: &Path) {
    let scope = team_agent::coordinator::WorkspacePath::new(ws.to_path_buf());
    let pid = fs::read_to_string(team_agent::coordinator::coordinator_pid_path(&scope)).ok();
    if let Some(pid) = pid.and_then(|text| text.trim().parse().ok()) {
        host.register_owned_pid(pid);
    }
}

// ---- the leader's computer ----

pub struct Desk {
    pub host: HermeticTestEnv,
    pub ws: PathBuf,
    pub far: PathBuf,
}

impl Desk {
    /// A terminal that leads the local team "home", in a workspace where mini is registered.
    pub fn new(tag: &str) -> Self {
        let desk = Self::bare(tag);
        desk.lead(&desk.host, "home");
        body(&desk.run(&["node", "add", "mini", "builder@mini", "--workspace", "/far/ws", "--json"]), 0);
        desk
    }
    pub fn bare(tag: &str) -> Self {
        let host = HermeticTestEnv::for_subprocess_with_leader(tag);
        let (ws, far) = (host.workspace("desk"), host.root().join("far"));
        fs::create_dir_all(ws.join(".team")).unwrap();
        fs::create_dir_all(&far).unwrap();
        script(&far.join("ssh"), FAR);
        let desk = Self { host, ws, far };
        desk.far(json!({"active": true, "mail": [], "scope": ready("0")}));
        desk
    }
    #[track_caller]
    pub fn lead(&self, terminal: &HermeticTestEnv, team: &str) {
        let args = ["start", "helper", "--team", team, "--provider", "fake", "--bypass", "false", "--json"];
        body(&self.from(terminal, &self.ws, &args), 0);
        assert!(self.team(team)["team_owner"]["pane_id"].is_string(), "FIXTURE: a terminal leads {team}");
    }
    /// Replace how the scripted computer behaves.
    pub fn far(&self, value: Value) {
        fs::write(self.far.join("far.next"), value.to_string()).unwrap();
        fs::rename(self.far.join("far.next"), self.far.join("far.json")).unwrap();
    }
    pub fn from(&self, terminal: &HermeticTestEnv, cwd: &Path, args: &[&str]) -> Output {
        let path = format!("{}:{}", self.far.display(), std::env::var("PATH").unwrap());
        terminal.run_cli_env(cwd, args, &[("PATH", &path), ("HOME", self.host.home().to_str().unwrap())])
    }
    /// In the leader's terminal.
    pub fn run(&self, args: &[&str]) -> Output {
        self.from(&self.host, &self.ws, args)
    }
    /// In no terminal at all.
    pub fn plain(&self, args: &[&str]) -> Output {
        let path = format!("{}:{}", self.far.display(), std::env::var("PATH").unwrap());
        Command::new(binary()).args(args).current_dir(&self.ws).env_clear().env("HOME", self.host.home()).env("PATH", path)
            .env("TMUX_TMPDIR", self.host.root()).env("LANG", "C.UTF-8").output().unwrap()
    }
    pub fn start(&self) -> Output {
        self.run(&[&["start", "worker", "--node", "mini"][..], &START].concat())
    }
    #[track_caller]
    pub fn started(&self) -> Value {
        let receipt = body(&self.start(), 0);
        assert_eq!(receipt["replies"], "auto", "replies return by themselves: {receipt}");
        assert!(receipt.get("reply_command").is_none() && receipt.get("reply_note").is_none(), "{receipt}");
        until(15, "the reply connection is open", || !self.holds().is_empty());
        receipt
    }
    pub fn team(&self, team: &str) -> Value {
        let state: Value = serde_json::from_slice(&fs::read(self.ws.join(".team/runtime/state.json")).unwrap()).unwrap();
        state["teams"][team].clone()
    }
    pub fn calls(&self, kind: &str) -> Vec<Value> {
        fs::read_to_string(self.far.join("calls.jsonl")).unwrap_or_default().lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap()).filter(|row| row["kind"] == kind).collect()
    }
    /// Reply connections seen so far, and commands seen so far.
    pub fn holds(&self) -> Vec<Value> {
        self.calls("call").into_iter().filter(|row| row["hold"] == true).collect()
    }
    pub fn commands(&self) -> Vec<Value> {
        self.calls("call").into_iter().filter(|row| row["hold"] == false).collect()
    }
    /// The process that opened the newest reply connection, and that connection.
    #[track_caller]
    pub fn returner(&self) -> (u64, u64) {
        let last = self.holds().pop().expect("a reply connection");
        (last["parent"].as_u64().unwrap(), last["pid"].as_u64().unwrap())
    }
    pub fn gone(&self) -> bool {
        self.holds().iter().all(|row| !alive(row["parent"].as_u64().unwrap()) && !alive(row["pid"].as_u64().unwrap()))
    }
    /// What the local leader mailbox holds, oldest first, without the fixture's own mail.
    #[track_caller]
    pub fn inbox(&self, team: &str) -> Vec<Value> {
        let page = body(&self.plain(&["inbox", "leader", "--team", team, "--after", "0", "-n", "100", "--json"]), 0);
        page["messages"].as_array().unwrap().iter()
            .filter(|row| row["sender"].as_str().is_some_and(|sender| sender.contains("node mini"))).cloned().collect()
    }
    #[track_caller]
    pub fn replies(&self, team: &str) -> Vec<String> {
        self.inbox(team).iter().filter(|row| row["sender"] == "worker on node mini")
            .map(|row| row["content"].as_str().unwrap().to_string()).collect()
    }
    #[track_caller]
    pub fn notices(&self, team: &str) -> usize {
        self.inbox(team).iter().filter(|row| row["sender"] == "node mini").count()
    }
    /// The leader's terminal as a person sees it.
    pub fn screen(&self, team: &str) -> String {
        let owner = self.team(team)["team_owner"].clone();
        let out = Command::new(fixture_tmux_binary()).args(["-S", owner["tmux_socket"].as_str().unwrap(), "capture-pane", "-p", "-J",
            "-S", "-300", "-t", owner["pane_id"].as_str().unwrap()]).output().unwrap();
        assert!(out.status.success(), "FIXTURE: {}", show(&out));
        String::from_utf8_lossy(&out.stdout).into_owned()
    }
}

impl Drop for Desk {
    fn drop(&mut self) {
        for row in self.holds() {
            for key in ["parent", "pid"] {
                let pid = row[key].as_u64().unwrap().to_string();
                let argv = Command::new("/bin/ps").args(["-ww", "-o", "command=", "-p", &pid]).output().unwrap().stdout;
                // Only processes that still name this fixture; a pid alone may have been reused.
                if String::from_utf8_lossy(&argv).contains(self.host.root().to_str().unwrap()) {
                    let _ = Command::new("/bin/kill").args(["-9", &pid]).output();
                }
            }
        }
        let _ = fs::remove_file(self.far.join("far.json"));
        own_coordinator(&self.host, &self.ws);
    }
}

// ---- the other computer ----

pub struct Host {
    pub env: HermeticTestEnv,
    pub ws: PathBuf,
    /// What a login there provides.
    pub login: BTreeMap<String, String>,
    head: Value,
}

pub struct Answer {
    pub scope: Option<Value>,
    pub text: String,
    pub code: Option<i32>,
}

impl Answer {
    #[track_caller]
    pub fn json(&self) -> Value {
        serde_json::from_str(self.text.trim()).unwrap_or_else(|e| panic!("one JSON document expected: {e}: {}", self.text))
    }
    #[track_caller]
    pub fn scope(&self, status: &str) -> Value {
        let scope = self.scope.clone().unwrap_or_else(|| panic!("a scope line before any other output: {}", self.text));
        assert_eq!(scope["status"], status, "{scope}");
        scope
    }
}

impl Host {
    /// Team alpha has one member, scout, whose terminal is this fixture's; nobody leads it yet.
    pub fn new(tag: &str) -> Self {
        let env = HermeticTestEnv::for_subprocess_with_leader(tag);
        let ws = env.workspace("there");
        fs::create_dir_all(ws.join(".team/runtime")).unwrap();
        let mut scout = json!({"status": "running", "provider": "fake", "agent_id": "scout"});
        env.bind_worker(&mut scout);
        let state = json!({"active_team_key": "alpha", "teams": {"alpha": {"status": "alive", "agents": {"scout": scout}}}});
        fs::write(ws.join(".team/runtime/state.json"), state.to_string()).unwrap();
        script(&env.root().join("login"), "#!/bin/sh\n[ \"$1\" = -lc ] || exit 97\nexec /bin/sh -c \"$2\"\n");
        let mut probe = Command::new("env");
        env.configure_command(&mut probe);
        let mut login: BTreeMap<String, String> = probe.get_envs()
            .filter_map(|(key, value)| Some((key.to_str()?.into(), value?.to_str()?.into())))
            .filter(|(key, _): &(String, String)| ["HOME", "PATH", "TMUX_TMPDIR"].contains(&key.as_str())).collect();
        login.insert("LANG".into(), "C.UTF-8".into());
        login.insert("SHELL".into(), env.root().join("login").to_str().unwrap().into());
        // One real request is the template, so its other header fields are never guessed.
        let desk = env.root().join("template");
        fs::create_dir_all(desk.join(".team")).unwrap();
        script(&desk.join("ssh"), FAR);
        fs::write(desk.join("far.json"), json!({"active": true, "mail": []}).to_string()).unwrap();
        let mut here = login.clone();
        here.insert("PATH".into(), format!("{}:{}", desk.display(), login["PATH"]));
        for args in [&["node", "add", "mini", "builder@mini", "--workspace", "/w", "--json"][..], &["inbox", "leader", "--node", "mini", "--json"]] {
            let out = Command::new(binary()).args(args).current_dir(&desk).env_clear().envs(&here).output().unwrap();
            assert!(out.status.success(), "FIXTURE: {}", show(&out));
        }
        let seen = fs::read_to_string(desk.join("calls.jsonl")).unwrap();
        let head = serde_json::from_str::<Value>(seen.lines().last().unwrap()).unwrap()["head"].clone();
        Self { env, ws, login, head }
    }
    pub fn open(&self, args: &[&str], ret: Option<Value>) -> Open {
        let mut head = self.head.clone();
        head["argv"] = json!(args);
        if let Some(ret) = ret {
            head["return"] = ret;
        }
        let mut child = Command::new(binary()).args(["__node-exec", NONCE]).current_dir(self.env.home()).env_clear().envs(&self.login)
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let mut out = BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        while !line.starts_with("team-agent-node ready ") {
            line.clear();
            assert!(out.read_line(&mut line).unwrap() > 0, "FIXTURE: the ready line");
        }
        writeln!(stdin, "{head}").unwrap();
        stdin.flush().unwrap();
        let (send, text) = channel();
        std::thread::spawn(move || {
            let mut all = String::new();
            let end = format!("team-agent-node end {NONCE} ");
            while out.read_line(&mut all).unwrap_or(0) > 0 && !all.lines().last().unwrap().starts_with(&end) {}
            let _ = send.send(all);
            let _ = out.read_to_end(&mut Vec::new());
        });
        Open { child, stdin: Some(stdin), text }
    }
    #[track_caller]
    pub fn call(&self, args: &[&str], ret: Option<Value>) -> Answer {
        let mut open = self.open(args, ret);
        open.stdin.take();
        open.answer(60)
    }
    /// A command on alpha here, as the given leader's computer would send it.
    #[track_caller]
    pub fn node(&self, args: &[&str], holder: Option<&str>) -> Answer {
        let args = [args, &["--workspace", self.ws.to_str().unwrap(), "--team", "alpha", "--json"]].concat();
        self.call(&args, holder.map(|holder| json!({"holder": holder})))
    }
    pub fn hold(&self, holder: &str, after: &str) -> Open {
        self.open(&["inbox", "leader", "--workspace", self.ws.to_str().unwrap(), "--team", "alpha", "--after", after,
            "--limit", "20", "--wait", "300", "--json"], Some(json!({"holder": holder, "hold": true})))
    }
    pub fn state(&self) -> Value {
        serde_json::from_slice(&fs::read(self.ws.join(".team/runtime/state.json")).unwrap()).unwrap()
    }
    pub fn change(&self, edit: impl Fn(&mut Value)) {
        let path = self.ws.join(".team/runtime/state.json");
        let mut state = self.state();
        edit(&mut state["teams"]["alpha"]);
        fs::write(path.with_extension("next"), state.to_string()).unwrap();
        fs::rename(path.with_extension("next"), path).unwrap();
    }
    /// The holder both ownership records name, and the epoch.
    #[track_caller]
    pub fn holder(&self) -> (Value, Value) {
        let team = self.state()["teams"]["alpha"].clone();
        let (owner, receiver) = (&team["team_owner"], &team["leader_receiver"]);
        assert_eq!((&owner["holder"], &owner["owner_epoch"]), (&receiver["holder"], &receiver["owner_epoch"]), "{team}");
        (owner["holder"].clone(), owner["owner_epoch"].clone())
    }
    /// In scout's own terminal.
    #[track_caller]
    pub fn scout(&self, text: &str) {
        let sent = body(&self.env.run_cli(&self.ws, &["send", "leader", text, "--team", "alpha", "--json"]), 0);
        assert_eq!(sent["status"], "stored", "FIXTURE: {sent}");
    }
    /// Another terminal on that computer takes the team.
    #[track_caller]
    pub fn terminal_claims(&self) {
        let other = HermeticTestEnv::for_subprocess_with_leader("m54-terminal");
        let args = ["claim-leader", "--team", "alpha", "--confirm", "--json"];
        body(&other.run_cli_env(&self.ws, &args, &[("HOME", self.env.home().to_str().unwrap())]), 0);
    }
    /// In no terminal: an operator, whatever the text claims.
    #[track_caller]
    pub fn stranger(&self, text: &str) {
        let out = Command::new(binary()).args(["send", "leader", text, "--team", "alpha", "--json"]).current_dir(&self.ws)
            .env_clear().envs(&self.login).output().unwrap();
        body(&out, 0);
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        own_coordinator(&self.env, &self.ws);
    }
}

/// A request whose input is still open, as a reply connection keeps it.
pub struct Open {
    pub child: Child,
    pub stdin: Option<ChildStdin>,
    text: Receiver<String>,
}

impl Open {
    pub fn waiting(&mut self) -> bool {
        self.child.try_wait().unwrap().is_none() && self.text.try_recv().is_err()
    }
    #[track_caller]
    pub fn answer(&mut self, seconds: u64) -> Answer {
        let all = self.text.recv_timeout(Duration::from_secs(seconds)).unwrap_or_else(|_| panic!("an answer within {seconds} s"));
        let end = format!("team-agent-node end {NONCE} ");
        let (text, code) = all.rsplit_once(&end).map_or((all.as_str(), None), |(text, code)| (text, code.trim().parse().ok()));
        let mark = format!("team-agent-node scope {NONCE} ");
        let (scope, text) = match text.strip_prefix(&mark).and_then(|rest| rest.split_once('\n')) {
            Some((scope, rest)) => (Some(serde_json::from_str(scope).expect("scope JSON")), rest),
            None => (None, text),
        };
        Answer { scope, text: text.to_string(), code }
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
