//! M53: a team started through a node is led by its own mailbox on that host.
//!
//! Black-box: only the built binary runs. The other host is a second HOME with a real terminal and the
//! built-in fake worker; a scripted ssh on PATH runs the remote command there, without that terminal.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "support/hermetic.rs"]
mod hermetic;

use hermetic::HermeticTestEnv;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Output};

const SSH: &str = r#"#!/usr/bin/env python3
import json, os, sys
with open(os.path.join(os.path.dirname(os.path.abspath(__file__)), 'remote-env.json')) as f: env = json.load(f)
os.chdir(env['HOME'])
os.execve('/bin/sh', ['/bin/sh', '-c', sys.argv[-1]], env)
"#;
const LOGIN: &str = "#!/bin/sh\n[ \"$1\" = -lc ] || exit 97\nexec /bin/sh -c \"$2\"\n";
const START: [&str; 8] = ["start", "worker", "--team", "alpha", "--provider", "fake", "--bypass", "false"];

struct Rig {
    host: HermeticTestEnv,
    /// The remote workspace; its name needs quoting in a shell.
    ws: PathBuf,
    here: PathBuf,
    remote: BTreeMap<String, String>,
}

impl Rig {
    fn new(tag: &str) -> Self {
        let host = HermeticTestEnv::for_subprocess_with_leader(tag);
        let ws = host.workspace("it's here");
        let here = host.root().join("here");
        for dir in ["home", ".team"] {
            fs::create_dir_all(here.join(dir)).unwrap();
        }
        for (name, body) in [("ssh", SSH), ("login", LOGIN)] {
            fs::write(here.join(name), body).unwrap();
            fs::set_permissions(here.join(name), fs::Permissions::from_mode(0o755)).unwrap();
        }
        let mut probe = Command::new("env");
        host.configure_command(&mut probe);
        let mut remote: BTreeMap<String, String> = probe.get_envs()
            .filter_map(|(key, value)| Some((key.to_str()?.into(), value?.to_str()?.into())))
            .filter(|(key, _): &(String, String)| ["HOME", "PATH", "TMUX_TMPDIR"].contains(&key.as_str())).collect();
        remote.insert("LANG".into(), "C.UTF-8".into());
        remote.insert("SHELL".into(), here.join("login").to_str().unwrap().into());
        // What a stale login environment may still carry must not count.
        let mut login = remote.clone();
        for (key, value) in [("TMUX", "/m53/absent,1,0"), ("TMUX_PANE", "%99"), ("TEAM_AGENT_ID", "ghost"),
            ("TEAM_AGENT_TEAM_ID", "ghost"), ("TEAM_AGENT_WORKSPACE", "/m53/absent")] {
            login.insert(key.into(), value.into());
        }
        fs::write(here.join("remote-env.json"), json!(login).to_string()).unwrap();
        let nodes = json!({"schema_version": 1, "nodes": {"mini": {"ssh_target": "builder@mini", "workspace": ws}}});
        fs::write(here.join(".team/nodes.json"), nodes.to_string()).unwrap();
        Self { host, ws, here, remote }
    }

    /// On this computer.
    fn here(&self, program: &str, args: &[&str]) -> Output {
        let path = format!("{}:{}", self.here.display(), self.remote["PATH"]);
        Command::new(program).args(args).current_dir(&self.here).env_clear().env("HOME", self.here.join("home"))
            .env("PATH", path).output().unwrap()
    }
    fn node(&self, args: &[&str]) -> Output {
        self.here(binary(), &[args, &["--node", "mini", "--json"]].concat())
    }
    /// On the other host, in its terminal.
    fn pane(&self, args: &[&str]) -> Output {
        self.host.run_cli(&self.ws, &[args, &["--json"]].concat())
    }
    /// On the other host, from no terminal and through no node.
    fn background(&self, args: &[&str]) -> Output {
        Command::new(binary()).args(args).arg("--json").current_dir(&self.ws).env_clear().envs(&self.remote).output().unwrap()
    }
    fn state(&self) -> Value {
        serde_json::from_slice(&fs::read(self.ws.join(".team/runtime/state.json")).unwrap()).unwrap()
    }
    fn team(&self) -> Value {
        self.state()["teams"]["alpha"].clone()
    }
    /// Who leads, and each member's status and pane.
    fn facts(&self) -> Value {
        let team = self.team();
        let members: Vec<_> = team["agents"].as_object().unwrap().iter().map(|(id, row)| json!([id, row["status"], row["pane_id"]])).collect();
        json!([team["team_owner"], team["leader_receiver"], members])
    }
    fn epoch(&self) -> u64 {
        self.team()["team_owner"]["owner_epoch"].as_u64().expect("owner_epoch")
    }
    fn worker(&self) -> Value {
        self.team()["agents"]["worker"]["status"].clone()
    }
    #[track_caller]
    fn led_by_node(&self) {
        let team = self.team();
        for record in ["team_owner", "leader_receiver"] {
            assert_eq!(team[record]["kind"], "node", "{record}: {team}");
            for field in ["host", "pane_id", "tmux_socket", "pid", "leader_pid", "ssh_target"] {
                assert!(team[record].get(field).is_none(), "{record}.{field}: {team}");
            }
        }
        assert_eq!(team["team_owner"]["owner_epoch"], team["leader_receiver"]["owner_epoch"], "{team}");
        assert!(self.epoch() > 0);
    }
    /// The words a shell sees, so any correct quoting is accepted.
    fn words(&self, command: &str) -> Vec<String> {
        let out = self.here("/bin/sh", &["-c", &format!("printf '%s\\n' {command}")]);
        String::from_utf8(out.stdout).unwrap().lines().map(String::from).collect()
    }
    /// The printed command that collects replies; its cursor is opaque.
    #[track_caller]
    fn reply_command(&self, receipt: &Value) -> String {
        let found = values(receipt, "reply_command");
        let command = found.first().and_then(Value::as_str).unwrap_or_else(|| panic!("reply_command: {receipt}"));
        let mut words = self.words(command);
        assert!(words.len() == 14 && !words[10].is_empty(), "{command}");
        words[10] = "CURSOR".into();
        assert_eq!(words, ["team-agent", "inbox", "leader", "--node", "mini", "--workspace", self.ws.to_str().unwrap(), "--team", "alpha",
            "--after", "CURSOR", "--wait", "600", "--json"], "{command}");
        command.into()
    }
    /// Refused for the team's owner, naming the exact command that takes the team over.
    #[track_caller]
    fn not_owner(&self, out: Output) {
        let body = refused(out, "team_owner_mismatch");
        let takeover = ["team-agent", "claim-leader", "--node", "mini", "--workspace", self.ws.to_str().unwrap(), "--team", "alpha", "--confirm"];
        let actions = values(&body, "action");
        assert!(actions.iter().filter_map(Value::as_str).any(|action| self.words(action) == takeover), "{body}");
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        let scope = team_agent::coordinator::WorkspacePath::new(self.ws.clone());
        let pid = fs::read_to_string(team_agent::coordinator::coordinator_pid_path(&scope)).ok();
        if let Some(pid) = pid.and_then(|text| text.trim().parse().ok()) {
            self.host.register_owned_pid(pid);
        }
    }
}

fn binary() -> &'static str {
    env!("CARGO_BIN_EXE_team-agent")
}
fn show(out: &Output) -> String {
    format!("exit {:?}\nstdout: {}\nstderr: {}", out.status.code(), String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr))
}
#[track_caller]
fn done(out: Output) -> Value {
    assert_eq!(out.status.code(), Some(0), "{}", show(&out));
    let body: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {}", show(&out)));
    assert_ne!(body["ok"], false, "{body}");
    body
}
#[track_caller]
fn refused(out: Output, reason: &str) -> Value {
    assert_eq!(out.status.code(), Some(1), "{}", show(&out));
    let body: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {}", show(&out)));
    assert!(body["ok"] == false && values(&body, "reason").contains(&json!(reason)), "{reason}: {body}");
    body
}
/// Every value of a field, wherever a receipt nests it. Lifecycle refusals quote the owner check as JSON text.
fn values(body: &Value, key: &str) -> Vec<Value> {
    match body {
        Value::Object(map) => map.iter().filter(|(name, _)| *name == key).map(|(_, value)| value.clone())
            .chain(map.values().flat_map(|value| values(value, key))).collect(),
        Value::Array(items) => items.iter().flat_map(|value| values(value, key)).collect(),
        Value::String(text) => text.find('{').and_then(|at| serde_json::from_str::<Value>(&text[at..]).ok())
            .map(|inner| values(&inner, key)).unwrap_or_default(),
        _ => Vec::new(),
    }
}

/// Control: passes before the feature exists. A terminal still leads, runs and stops its own team.
#[test]
fn a_terminal_leads_its_team_as_before() {
    let rig = Rig::new("m53-pane");
    done(rig.pane(&START));
    let team = rig.team();
    assert!(team["team_owner"]["pane_id"].is_string() && team["team_owner"]["kind"] != "node", "{team}");
    assert_eq!(rig.worker(), "running");
    refused(rig.background(&["stop", "worker", "--team", "alpha"]), "team_owner_mismatch");
    done(rig.pane(&["stop", "worker", "--team", "alpha"]));
    assert_eq!(rig.worker(), "stopped");
}

#[test]
fn a_team_started_through_a_node_is_led_by_its_mailbox() {
    let rig = Rig::new("m53-create");
    fs::write(rig.here.join("role.md"), "---\nprovider: fake\n---\nOnly written here 团队\n").unwrap();
    let start = done(rig.node(&["start", "worker", "--team", "alpha", "--bypass", "false", "--role-file", "role.md"]));
    assert_eq!(values(&start, "leader_bind_ok"), [json!(true)], "{start}");
    rig.reply_command(&start);
    rig.led_by_node();
    assert!(rig.host.registry_entries().is_empty(), "a mailbox is not registered as a terminal leader");
    assert_eq!(rig.worker(), "running");
    let state = rig.state().to_string();
    let role = values(&start, "role_file").first().and_then(Value::as_str).map(PathBuf::from).expect("role path");
    assert!(role.starts_with(&rig.ws) && role.is_file(), "only the managed role file is recorded: {}", role.display());
    let text = fs::read_to_string(&role).unwrap();
    assert!(text.contains("Only written here 团队"), "the local role is used: {text}");
    for foreign in ["builder@mini", "role.md\"", "ghost", "/m53/absent"] {
        assert!(!state.contains(foreign) && !start.to_string().contains(foreign), "{foreign}: {start} {state}");
    }

    let plan = done(rig.node(&["start", "other", "--team", "alpha", "--dry-run"]));
    assert_eq!(plan["steps"][0]["declaration"]["provider"], "pi", "the default without a leader program: {plan}");
    assert_eq!(done(rig.node(&["leaders"]))["leaders"], json!([]));
    let human = rig.here(binary(), &["start", "second", "--team", "alpha", "--provider", "fake", "--bypass", "false", "--node", "mini"]);
    let shown = String::from_utf8_lossy(&human.stdout).into_owned();
    assert!(human.status.success() && shown.contains("Leader: mailbox.") && shown.contains("Replies: team-agent inbox leader --node mini "), "{}", show(&human));

    let doctor = done(rig.node(&["doctor", "--team", "alpha"]));
    let link = doctor["links"].as_array().unwrap().iter().find(|link| link["id"] == "L6").unwrap();
    assert!(link["status"] == "PASS" && link["message"].as_str().unwrap().contains("leader mailbox"), "{link}");
    let comms = done(rig.node(&["doctor", "--comms", "--team", "alpha"]));
    assert_eq!(comms["checks"]["receiver_binding"]["status"], "pass", "{comms}");

    // The two halves of the record no longer agree.
    let mut state = rig.state();
    state["teams"]["alpha"]["leader_receiver"]["owner_epoch"] = json!(rig.epoch() + 1);
    fs::write(rig.ws.join(".team/runtime/state.json"), state.to_string()).unwrap();
    let doctor = rig.node(&["doctor", "--team", "alpha"]);
    assert_eq!(doctor.status.code(), Some(1), "{}", show(&doctor));
    assert!(show(&doctor).contains("node_leader_mismatch"), "{}", show(&doctor));
}

#[test]
fn replies_wait_in_the_mailbox_for_the_printed_command() {
    let rig = Rig::new("m53-reply");
    done(rig.node(&START));
    let mail = |text: &str| {
        let receipt = done(rig.background(&["send", "leader", text, "--team", "alpha"]));
        assert_eq!((&receipt["ok"], &receipt["status"], &receipt["live"]), (&json!(true), &json!("stored"), &json!(false)), "{receipt}");
        assert!(receipt.get("delivery_error").is_none(), "a mailbox leader is not a failed delivery: {receipt}");
    };
    mail("before the task");
    let sent = done(rig.node(&["send", "worker", "the task", "--team", "alpha"]));
    let command = rig.reply_command(&sent);
    mail("after the task");
    let got = done(rig.here("/bin/sh", &["-c", &command]));
    assert_eq!(values(&got, "content"), [json!("after the task")], "exactly what arrived since the send: {got}");
    assert_eq!(got["node"], "mini");
    let inbox = done(rig.node(&["inbox", "worker", "--team", "alpha"]));
    assert_eq!(values(&inbox, "sender"), [json!("leader")], "{inbox}");
}

#[test]
fn a_node_runs_its_team_and_others_must_confirm_to_take_it() {
    let rig = Rig::new("m53-own");
    done(rig.node(&START));
    let epoch = rig.epoch();
    done(rig.node(&["agent", "clone", "worker", "--as", "second", "--team", "alpha"]));
    done(rig.node(&["stop", "worker", "--team", "alpha"]));
    assert_eq!(rig.worker(), "stopped");
    done(rig.node(&["start", "worker", "--team", "alpha"]));
    rig.reply_command(&done(rig.node(&["restart", "--team", "alpha"])));
    let again = done(rig.node(&["claim-leader", "--team", "alpha"]));
    assert_eq!((again["status"].as_str(), rig.epoch()), (Some("claimed"), epoch), "{again}");
    rig.led_by_node();

    // Coming from the node is a property of one call: neither a process there nor a terminal has it.
    let before = rig.facts();
    refused(rig.background(&["stop", "worker", "--team", "alpha"]), "team_owner_mismatch");
    refused(rig.pane(&["stop", "worker", "--team", "alpha"]), "team_owner_mismatch");
    refused(rig.pane(&["claim-leader", "--team", "alpha"]), "force_confirm_required");
    assert_eq!(rig.facts(), before);

    // Forgetting the address here changes nothing there.
    done(rig.here(binary(), &["node", "remove", "mini", "--json"]));
    assert_eq!(rig.facts(), before);

    done(rig.pane(&["claim-leader", "--team", "alpha", "--confirm"]));
    assert!(rig.epoch() == epoch + 1 && rig.team()["team_owner"]["pane_id"].is_string(), "{}", rig.team());
    done(rig.pane(&["stop", "worker", "--team", "alpha"]));
}

#[test]
fn a_live_terminal_leader_is_replaced_only_with_confirmation() {
    let rig = Rig::new("m53-live");
    done(rig.pane(&START));
    let sent = done(rig.node(&["send", "worker", "a question", "--team", "alpha"]));
    assert!(values(&sent, "reply_command").is_empty(), "replies go to the terminal leader: {sent}");
    let inbox = done(rig.node(&["inbox", "worker", "--team", "alpha"]));
    assert_eq!(values(&inbox, "sender"), [json!("operator")], "{inbox}");

    let (epoch, before) = (rig.epoch(), rig.facts());
    for args in [&["stop", "worker", "--team", "alpha"][..], &["stop", "--team", "alpha"], &["restart", "--team", "alpha"],
        &["start", "other", "--team", "alpha", "--provider", "fake", "--bypass", "false"],
        &["agent", "clone", "worker", "--as", "other", "--team", "alpha"]] {
        rig.not_owner(rig.node(args));
        assert_eq!(rig.facts(), before, "{args:?}");
    }
    let unnamed = rig.node(&["claim-leader", "--confirm"]);
    assert_eq!(unnamed.status.code(), Some(2), "a node claim names its team: {}", show(&unnamed));
    refused(rig.node(&["claim-leader", "--team", "alpha"]), "force_confirm_required");
    assert_eq!(rig.epoch(), epoch);

    done(rig.node(&["claim-leader", "--team", "alpha", "--confirm"]));
    rig.led_by_node();
    assert_eq!(rig.epoch(), epoch + 1);
    refused(rig.pane(&["stop", "worker", "--team", "alpha"]), "team_owner_mismatch");
    done(rig.node(&["stop", "worker", "--team", "alpha"]));
    assert_eq!(rig.worker(), "stopped");
}

#[test]
fn a_team_whose_terminal_is_gone_is_adopted_without_confirmation() {
    let rig = Rig::new("m53-gone");
    done(rig.pane(&START));
    let owner = rig.team()["team_owner"].clone();
    let killed = Command::new(hermetic::fixture_tmux_binary())
        .args(["-S", owner["tmux_socket"].as_str().unwrap(), "kill-session", "-t", "fixture-caller"]).output().unwrap();
    assert!(killed.status.success(), "FIXTURE: {}", show(&killed));
    done(rig.node(&["start", "second", "--team", "alpha", "--provider", "fake", "--bypass", "false", "--dry-run"]));
    done(rig.node(&["stop", "worker", "--team", "alpha"]));
    assert_eq!(rig.team()["team_owner"], owner, "a preview and a stop do not change the leader");
    done(rig.node(&["start", "second", "--team", "alpha", "--provider", "fake", "--bypass", "false"]));
    rig.led_by_node();
    assert!(rig.epoch() > owner["owner_epoch"].as_u64().unwrap());
}
