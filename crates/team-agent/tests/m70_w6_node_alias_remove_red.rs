// r6-hermetic-static-guard: real-machine isolation. Every command starts from env_clear with a private HOME and
// TMUX_TMPDIR under one owned root. The leaders' terminals run on private TMUX sockets below such roots, and the
// workspace with its .team/runtime/state.json and .team/nodes.json is a directory inside the first one. Dropping
// the fixture ends the reply connections, closes the tmux servers and removes the roots.
//! RC-2836: several names in one workspace may lead to the same node. Replies follow the SSH address, compared as
//! exact text: they keep coming, under a name that is still registered, until the last such name is removed.
//!
//! Black-box: the built binary runs in real terminal leaders, and a scripted ssh plays the other computer.
//! Observed are receipts, the registration list, the leaders' mailboxes and the reply connections' processes.
//! Not covered here: a real network, a reader that cannot be ended, and real agent programs.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "support/hermetic.rs"]
mod hermetic;
#[path = "support/m54_node_return.rs"]
mod rig;

use hermetic::HermeticTestEnv;
use rig::{alive, body, cursor, mail, until, Desk};
use serde_json::{json, Value};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_team-agent");
const ADDRESS: &str = "builder@mini";
const WS: &str = "/far/ws";
const OTHER_WS: &str = "/far/other";
/// A reply normally arrives within a second.
const PATIENCE: u64 = 20;

/// A leader of the local team "home", and a scripted node with a team called alpha.
struct Rig {
    desk: Desk,
    sent: Vec<Value>,
}

impl Rig {
    fn new(tag: &str) -> Self {
        let desk = Desk::bare(tag);
        desk.lead(&desk.host, "home");
        Self {
            desk,
            sent: Vec::new(),
        }
    }

    fn command(&self, terminal: &HermeticTestEnv, args: &[&str]) -> Command {
        let path = format!(
            "{}:{}",
            self.desk.far.display(),
            std::env::var("PATH").unwrap()
        );
        let mut command = Command::new(BIN);
        command.args(args).arg("--json").current_dir(&self.desk.ws);
        terminal.configure_command(&mut command);
        command.env("PATH", path).env("HOME", self.desk.host.home());
        command
    }

    /// In the terminal of the leader of "home".
    #[track_caller]
    fn ok(&self, args: &[&str]) -> Value {
        body(&self.command(&self.desk.host, args).output().unwrap(), 0)
    }

    #[track_caller]
    fn register(&self, name: &str, address: &str, workspace: &str) {
        let receipt = self.ok(&["node", "add", name, address, "--workspace", workspace]);
        assert_eq!(receipt["status"], "added", "FIXTURE: {receipt}");
    }

    #[track_caller]
    fn remove(&self, name: &str) {
        let receipt = self.ok(&["node", "remove", name]);
        assert_eq!(
            receipt,
            json!({"ok": true, "status": "removed", "node": name})
        );
    }

    #[track_caller]
    fn names(&self) -> Vec<String> {
        let listed = self.ok(&["node", "list"]);
        listed["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n["name"].as_str().unwrap().into())
            .collect()
    }

    /// How the node behaves from now on: the mail sent so far, and any extra settings.
    fn node(&self, extra: Value) {
        let mut far = json!({"active": true, "mail": self.sent});
        far.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        self.desk.far(far);
    }

    /// A member there writes to its leader.
    fn reply(&mut self, text: &str) {
        self.sent.push(mail(self.sent.len() + 1, text));
        self.node(json!({}));
    }

    /// Lead alpha in this remote workspace through this name; its replies are promised to the caller's team.
    #[track_caller]
    fn lead_through(
        &self,
        terminal: &HermeticTestEnv,
        name: &str,
        address: &str,
        workspace: &str,
    ) -> u64 {
        let position = cursor(self.sent.len());
        let after = if self.sent.is_empty() { "0" } else { &position };
        let scope =
            json!({"status": "ready", "workspace": workspace, "team": "alpha", "after": after});
        self.node(json!({"scope": scope}));
        let args = [
            "claim-leader",
            "--team",
            "alpha",
            "--node",
            name,
            "--workspace",
            workspace,
        ];
        let receipt = body(&self.command(terminal, &args).output().unwrap(), 0);
        assert_eq!(
            receipt["replies"], "auto",
            "FIXTURE: replies are promised through {name}: {receipt}"
        );
        until(15, "FIXTURE: the reply connection is open", || {
            !self.readers(address, workspace).is_empty()
        });
        self.reader(address, workspace)
    }

    fn lead(&self, name: &str) -> u64 {
        self.lead_through(&self.desk.host, name, ADDRESS, WS)
    }

    /// Processes that opened a reply connection to this address and remote workspace and still run.
    fn readers(&self, address: &str, workspace: &str) -> Vec<u64> {
        let mut pids: Vec<u64> = self
            .desk
            .holds()
            .iter()
            .filter(|row| row["args"].as_array().unwrap().contains(&json!(address)))
            .filter(|row| {
                row["head"]["argv"]
                    .as_array()
                    .unwrap()
                    .contains(&json!(workspace))
            })
            .map(|row| row["parent"].as_u64().unwrap())
            .collect();
        pids.sort_unstable();
        pids.dedup();
        pids.retain(|pid| alive(*pid));
        pids
    }

    #[track_caller]
    fn reader(&self, address: &str, workspace: &str) -> u64 {
        let readers = self.readers(address, workspace);
        assert_eq!(
            readers.len(),
            1,
            "one reader for {address} {workspace}: {readers:?}"
        );
        readers[0]
    }

    /// Everything from a node in this team's leader mailbox: sender and text, oldest first.
    #[track_caller]
    fn mailbox(&self, team: &str) -> Vec<(String, String)> {
        let args = [
            "inbox", "leader", "--team", team, "--after", "0", "-n", "100",
        ];
        let text = |value: &Value| value.as_str().unwrap_or_default().to_string();
        let page = self.ok(&args);
        let rows = page["messages"].as_array().unwrap().iter();
        rows.map(|row| (text(&row["sender"]), text(&row["content"])))
            .filter(|(sender, _)| sender.contains("node "))
            .collect()
    }

    /// The mailbox holds exactly these replies, each once, under these names.
    #[track_caller]
    fn holds(&self, team: &str, what: &str, expected: &[(&str, &str)]) {
        let wanted: Vec<(String, String)> = expected
            .iter()
            .map(|(name, text)| (format!("worker on node {name}"), text.to_string()))
            .collect();
        let end = Instant::now() + Duration::from_secs(PATIENCE);
        let mut found = self.mailbox(team);
        while found.len() < wanted.len() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(100));
            found = self.mailbox(team);
        }
        assert_eq!(
            found,
            wanted,
            "RC-2836: {what}. Registered: {:?}. Reply connections still open: {}",
            self.names(),
            !self.desk.gone()
        );
    }
}

// ---- one name goes, the address stays registered ----

#[test]
fn removing_the_name_that_started_replies_keeps_them_coming_under_the_other_name() {
    // The second default workspace is not part of the comparison.
    for (tag, second) in [("m70-first", WS), ("m70-first-ws", "/far/elsewhere")] {
        let mut rig = Rig::new(tag);
        rig.register("old", ADDRESS, WS);
        let reader = rig.lead("old");
        rig.register("new", ADDRESS, second);
        rig.reply("one");
        rig.holds("home", "both names exist", &[("old", "one")]);
        let commands = rig.desk.commands().len();

        rig.remove("old");
        assert_eq!(rig.names(), ["new"]);
        rig.reply("two");
        rig.reply("three");
        rig.holds(
            "home",
            "'new' still has the address, so replies go on under it, each once and in order",
            &[("old", "one"), ("new", "two"), ("new", "three")],
        );
        assert_eq!(
            rig.reader(ADDRESS, WS),
            reader,
            "the shared reader was not ended"
        );
        assert_eq!(
            rig.desk.commands().len(),
            commands,
            "nobody had to run a command on the node"
        );
    }
}

#[test]
fn a_reader_whose_name_is_gone_takes_the_first_remaining_name_in_order() {
    let mut rig = Rig::new("m70-order");
    rig.register("mini", ADDRESS, WS);
    rig.lead("mini");
    // Neither the first nor the last one registered.
    for name in ["zulu", "beta", "kilo"] {
        rig.register(name, ADDRESS, WS);
    }
    // First in order, but another address.
    rig.register("alone", "alone@mini", WS);
    rig.remove("mini");
    rig.reply("one");
    rig.holds(
        "home",
        "the first remaining name with the address",
        &[("beta", "one")],
    );
}

#[test]
fn a_notice_after_the_removal_names_a_registered_node() {
    let mut rig = Rig::new("m70-notice");
    rig.register("old", ADDRESS, WS);
    rig.lead("old");
    rig.register("new", ADDRESS, WS);
    rig.reply("one");
    rig.holds("home", "both names exist", &[("old", "one")]);
    rig.remove("old");
    rig.node(json!({"raw": "{broken"}));
    let end = Instant::now() + Duration::from_secs(PATIENCE);
    while rig.mailbox("home").len() < 2 && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(100));
    }
    let senders: Vec<String> = rig
        .mailbox("home")
        .into_iter()
        .map(|(sender, _)| sender)
        .collect();
    assert_eq!(
        senders,
        ["worker on node old", "node new"],
        "RC-2836: the leader is told once that the reader stopped, under the name that is left"
    );
}

#[test]
fn a_removed_name_registered_for_another_address_is_not_used_for_the_old_one() {
    let mut rig = Rig::new("m70-moved");
    rig.register("mini", ADDRESS, WS);
    rig.lead("mini");
    rig.register("spare", ADDRESS, WS);
    rig.remove("mini");
    rig.register("mini", "builder@elsewhere", WS);
    rig.reply("one");
    rig.holds(
        "home",
        "'mini' now means another computer",
        &[("spare", "one")],
    );
}

#[test]
fn a_removal_while_the_node_is_unreachable_loses_no_reply() {
    let mut rig = Rig::new("m70-down");
    rig.register("old", ADDRESS, WS);
    rig.lead("old");
    rig.register("new", ADDRESS, WS);
    rig.node(json!({"down": true}));
    until(20, "FIXTURE: a retry while the link is down", || {
        !rig.desk.calls("down").is_empty()
    });
    rig.remove("old");
    rig.reply("one");
    rig.holds(
        "home",
        "the reader reconnects under the name that is left",
        &[("new", "one")],
    );
}

#[test]
fn two_removals_at_once_keep_replies_coming_through_the_third_name() {
    let mut rig = Rig::new("m70-pair");
    rig.register("one", ADDRESS, WS);
    rig.lead("one");
    rig.register("two", ADDRESS, WS);
    rig.register("three", ADDRESS, WS);
    remove_together(&rig, ["one", "two"]);
    assert_eq!(rig.names(), ["three"]);
    rig.reply("still here");
    rig.holds(
        "home",
        "'three' still has the address",
        &[("three", "still here")],
    );
    rig.remove("three");
    assert!(
        rig.desk.gone(),
        "nothing stays once the last removal returns"
    );
}

/// Both commands run at the same time.
#[track_caller]
fn remove_together(rig: &Rig, names: [&str; 2]) {
    let children = names.map(|name| {
        let mut command = rig.command(&rig.desk.host, &["node", "remove", name]);
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    });
    for (name, child) in names.into_iter().zip(children) {
        let receipt = body(&child.wait_with_output().unwrap(), 0);
        assert_eq!(receipt["status"], "removed", "{name}: {receipt}");
    }
}

// ---- the last name goes ----

#[test]
fn the_last_removal_ends_a_reader_whose_own_name_went_long_before() {
    let mut rig = Rig::new("m70-chain");
    rig.register("first", ADDRESS, WS);
    let reader = rig.lead("first");
    rig.register("second", ADDRESS, WS);
    rig.remove("first");
    rig.reply("one");
    rig.holds(
        "home",
        "'second' still has the address",
        &[("second", "one")],
    );
    rig.register("third", ADDRESS, WS);
    rig.remove("second");
    rig.reply("two");
    rig.holds(
        "home",
        "'third' still has the address",
        &[("second", "one"), ("third", "two")],
    );
    assert_eq!(rig.reader(ADDRESS, WS), reader, "one reader all along");

    rig.remove("third");
    assert!(
        rig.desk.gone(),
        "no reader and no ssh stay once the last removal returns"
    );
    rig.reply("nobody asked for this");
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(rig.mailbox("home").len(), 2, "no name, no replies");
}

#[test]
fn the_last_removal_ends_the_readers_of_every_local_team_whichever_name_started_them() {
    for (tag, order) in [
        ("m70-teams", ["left", "right"]),
        ("m70-teams-rev", ["right", "left"]),
    ] {
        let second = HermeticTestEnv::for_subprocess_with_leader("m70-office");
        let mut rig = Rig::new(tag);
        rig.desk.lead(&second, "office");
        rig.register("left", ADDRESS, WS);
        rig.register("right", ADDRESS, OTHER_WS);
        let home = rig.lead_through(&rig.desk.host, "left", ADDRESS, WS);
        let office = rig.lead_through(&second, "right", ADDRESS, OTHER_WS);
        assert_ne!(home, office, "FIXTURE: each local team has its own reader");

        rig.remove(order[0]);
        rig.reply("one");
        for team in ["home", "office"] {
            rig.holds(
                team,
                &format!("{:?} still has the address", order[1]),
                &[(order[1], "one")],
            );
        }
        rig.remove(order[1]);
        assert!(
            !alive(home) && !alive(office),
            "{order:?}: both readers ended before the last removal returned"
        );
        assert!(rig.desk.gone(), "{order:?}: and so did their ssh");
    }
}

// ---- controls: these hold before the fix as well ----

#[test]
fn control_removing_a_later_name_changes_nothing_for_the_reader() {
    let mut rig = Rig::new("m70-later");
    rig.register("mini", ADDRESS, WS);
    let reader = rig.lead("mini");
    // One sorts before the reader's own name, one after; its own name still wins.
    rig.register("aaa", ADDRESS, WS);
    rig.register("zzz", ADDRESS, WS);
    rig.reply("one");
    rig.holds("home", "all names exist", &[("mini", "one")]);
    rig.remove("zzz");
    rig.reply("two");
    rig.holds(
        "home",
        "its own name is still registered",
        &[("mini", "one"), ("mini", "two")],
    );
    assert_eq!(rig.reader(ADDRESS, WS), reader);
}

#[test]
fn control_one_name_that_serves_two_teams_ends_both_readers() {
    let second = HermeticTestEnv::for_subprocess_with_leader("m70-office");
    let rig = Rig::new("m70-single");
    rig.desk.lead(&second, "office");
    rig.register("mini", ADDRESS, WS);
    let home = rig.lead("mini");
    let office = rig.lead_through(&second, "mini", ADDRESS, OTHER_WS);
    assert_ne!(home, office, "FIXTURE: each local team has its own reader");
    rig.remove("mini");
    assert!(
        !alive(home) && !alive(office) && rig.desk.gone(),
        "nothing stays once the removal returns"
    );
}

#[test]
fn control_another_spelling_of_the_address_does_not_keep_the_reader() {
    let spelled = "ssh://builder@mini";
    // A name that was never used, then one with its own reader.
    for (tag, used) in [("m70-spell", false), ("m70-spell-used", true)] {
        let mut rig = Rig::new(tag);
        rig.register("mini", ADDRESS, WS);
        rig.register("other", spelled, WS);
        let reader = rig.lead("mini");
        let kept = used.then(|| rig.lead_through(&rig.desk.host, "other", spelled, WS));
        rig.remove("mini");
        assert!(
            !alive(reader),
            "the last name with exactly this address is gone, so is its reader"
        );
        assert!(rig.readers(ADDRESS, WS).is_empty());
        rig.reply("one");
        if let Some(kept) = kept {
            rig.holds(
                "home",
                "the other address has its own reader",
                &[("other", "one")],
            );
            assert_eq!(rig.reader(spelled, WS), kept);
        } else {
            std::thread::sleep(Duration::from_secs(3));
            assert!(
                rig.desk.gone() && rig.mailbox("home").is_empty(),
                "no reply was promised through 'other'"
            );
        }
    }
}

#[test]
fn control_two_removals_at_once_of_the_only_names_leave_nothing() {
    let rig = Rig::new("m70-both");
    rig.register("one", ADDRESS, WS);
    rig.lead("one");
    rig.register("two", ADDRESS, WS);
    remove_together(&rig, ["one", "two"]);
    assert!(rig.names().is_empty());
    assert!(rig.desk.gone(), "nothing stays once both removals returned");
}

#[test]
fn control_a_reader_that_was_already_dead_resumes_from_its_position_through_the_other_name() {
    let mut rig = Rig::new("m70-dead");
    rig.register("old", ADDRESS, WS);
    let reader = rig.lead("old");
    rig.register("new", ADDRESS, WS);
    rig.reply("one");
    rig.holds("home", "both names exist", &[("old", "one")]);
    // The next read starts after "one", so that position is saved.
    until(15, "FIXTURE: the position is saved", || {
        let last = rig.desk.holds().pop().unwrap();
        last["head"]["argv"]
            .as_array()
            .unwrap()
            .contains(&json!(cursor(1)))
    });
    let _ = Command::new("/bin/kill")
        .args(["-9", &reader.to_string()])
        .status()
        .unwrap();
    until(10, "FIXTURE: the reader and its ssh are gone", || {
        rig.desk.gone()
    });
    rig.remove("old");
    rig.reply("two");
    let scope = json!({"status": "ready", "workspace": WS, "team": "alpha", "after": cursor(2)});
    rig.node(json!({"scope": scope}));
    let sent = rig.ok(&[
        "send", "worker", "go on", "--team", "alpha", "--node", "new",
    ]);
    assert_eq!(sent["replies"], "auto", "{sent}");
    rig.holds(
        "home",
        "it goes on from the saved position",
        &[("old", "one"), ("new", "two")],
    );
}
