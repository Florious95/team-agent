// r6-hermetic-static-guard: real-machine isolation. Every process starts from env_clear with a private HOME and
// TMUX_TMPDIR under one owned root. The leader's terminal runs on a private TMUX socket below that root, and both
// workspaces with their .team/runtime/state.json are directories inside it. Dropping the root closes its tmux
// server and removes it.
//! Replies from a team on another computer, through the real CLI on both computers.
//!
//! RC-2836: two registered names may lead to the same computer, for example while renaming one. Removing one
//! name must not cut off the replies a leader was promised through the other.
//!
//! RC-2850: when the other computer cannot read its mailbox, the leader must be told that replies will not
//! come by themselves, and no reply may be lost.
//!
//! Only ssh is a stand-in: it runs the command on this computer in the other side's environment. The leader is
//! a real terminal, and the registrations, the reply connection and both mailboxes are the product's own.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "support/hermetic.rs"]
mod hermetic;
#[path = "support/m54_node_return.rs"]
mod rig;

use rig::{alive, body, show, Desk, Host};
use serde_json::{json, Value};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_team-agent");
/// A reply normally arrives within two seconds.
const PATIENCE: u64 = 20;

fn within(seconds: u64, mut ready: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + Duration::from_secs(seconds);
    while !ready() {
        if Instant::now() >= end {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    true
}

/// A leader here, and a team called alpha with the member scout on the other computer.
struct Pair {
    desk: Desk,
    host: Host,
}

impl Pair {
    fn new(tag: &str) -> Self {
        let (desk, host) = (Desk::bare(tag), Host::new(&format!("{tag}-far")));
        desk.lead(&desk.host, "home");
        desk.far(json!({"pass": host.login}));
        Self { desk, host }
    }

    /// In the leader's terminal.
    fn run(&self, args: &[&str]) -> Output {
        let path = format!(
            "{}:{}",
            self.desk.far.display(),
            std::env::var("PATH").unwrap()
        );
        let mut command = Command::new(BIN);
        command.args(args).current_dir(&self.desk.ws);
        self.desk.host.configure_command(&mut command);
        command.env("PATH", path).output().unwrap()
    }

    #[track_caller]
    fn ok(&self, args: &[&str]) -> Value {
        body(&self.run(&[args, &["--json"]].concat()), 0)
    }

    fn register(&self, name: &str) {
        let there = self.host.ws.to_str().unwrap();
        assert_eq!(
            self.ok(&["node", "add", name, "builder@mini", "--workspace", there])["status"],
            "added"
        );
    }

    fn names(&self) -> Vec<String> {
        let listed = self.ok(&["node", "list"]);
        listed["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n["name"].as_str().unwrap().to_string())
            .collect()
    }

    /// Lead alpha through this name, and be promised its replies in this conversation.
    #[track_caller]
    fn lead_through(&self, name: &str) {
        let receipt = self.ok(&["claim-leader", "--team", "alpha", "--node", name]);
        assert_eq!(
            receipt["replies"], "auto",
            "replies are promised through {name}: {receipt}"
        );
    }

    /// Everything the leader's own mailbox holds.
    fn mailbox(&self) -> Vec<Value> {
        let page = self.ok(&[
            "inbox", "leader", "--team", "home", "--after", "0", "-n", "100",
        ]);
        page["messages"].as_array().unwrap().clone()
    }

    fn count(&self, text: &str) -> usize {
        self.mailbox()
            .iter()
            .filter(|row| row["content"] == text)
            .count()
    }

    /// Reply connections still open: the process that keeps each one, and its ssh.
    fn readers(&self) -> Vec<u64> {
        let mut pids: Vec<u64> = self
            .desk
            .calls("pass")
            .iter()
            .filter(|row| {
                row["args"]
                    .as_array()
                    .unwrap()
                    .contains(&json!("ControlMaster=no"))
            })
            .flat_map(|row| {
                [
                    row["parent"].as_u64().unwrap(),
                    row["pid"].as_u64().unwrap(),
                ]
            })
            .filter(|pid| alive(*pid))
            .collect();
        pids.sort_unstable();
        pids.dedup();
        pids
    }

    #[track_caller]
    fn reply_arrives(&self, text: &str) {
        self.host.scout(text);
        assert!(
            within(PATIENCE, || self.count(text) == 1),
            "{text} did not arrive: {:?}",
            self.mailbox()
        );
    }

    fn far_log(&self) -> PathBuf {
        let dir = self.host.ws.join(".team/inbox/alpha/leader");
        let mut files = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().path());
        files
            .find(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
            .unwrap()
    }
}

impl Drop for Pair {
    /// End the reply connection first; it would write into the directories being removed.
    fn drop(&mut self) {
        let root = self.desk.host.root().to_str().unwrap().to_string();
        for pid in self.readers() {
            let pid = pid.to_string();
            let argv = Command::new("/bin/ps")
                .args(["-ww", "-o", "command=", "-p", &pid])
                .output()
                .unwrap();
            // Only a process that still names this fixture; its ssh ends with it.
            if String::from_utf8_lossy(&argv.stdout).contains(&root) {
                let _ = Command::new("/bin/kill").args(["-9", &pid]).output();
            }
        }
        within(5, || self.readers().is_empty());
    }
}

// ---- RC-2836 ----

#[test]
fn removing_the_first_name_keeps_replies_coming_through_the_second() {
    let pair = Pair::new("m70-first");
    pair.register("old");
    pair.lead_through("old");
    pair.reply_arrives("before the second name");
    pair.register("new");
    pair.lead_through("new");
    pair.reply_arrives("while both names exist");

    let removed = pair.ok(&["node", "remove", "old"]);
    assert_eq!(pair.names(), ["new"], "the second name is still registered");
    let before = pair.mailbox().len();
    pair.host.scout("after the first name is gone");
    let arrived = within(PATIENCE, || pair.count("after the first name is gone") == 1);
    let readers = pair.readers();
    let told = pair.mailbox().len() - before - usize::from(arrived);

    // Where the reply is, and what brings it back.
    let there = pair.ok(&[
        "inbox", "leader", "--team", "alpha", "--node", "new", "-n", "10",
    ]);
    let waiting = there.to_string().contains("after the first name is gone");
    let sent = pair.ok(&[
        "send",
        "scout",
        "are you done?",
        "--team",
        "alpha",
        "--node",
        "new",
    ]);
    let resumed = within(PATIENCE, || pair.count("after the first name is gone") == 1);
    let copies = pair.count("after the first name is gone");
    println!(
        "FACTS remove-first: receipt={removed} arrived={arrived} readers={readers:?} notices={told} \
         kept-there={waiting} next-send-replies={} arrived-after-next-send={resumed} copies={copies}",
        sent["replies"]
    );
    assert!(
        arrived,
        "the leader was promised replies through 'new', which is still registered, yet a reply sent after \
         'old' was removed did not arrive in {PATIENCE} s. Removal receipt: {removed}. Reply connections \
         left: {readers:?}. Notices to the leader: {told}. Still in the other computer's mailbox: {waiting}. \
         Arrived after the leader's next send: {resumed}."
    );
    assert_eq!(copies, 1, "exactly once");
}

#[test]
fn removing_the_second_name_keeps_replies_coming_through_the_first() {
    let pair = Pair::new("m70-second");
    pair.register("old");
    pair.lead_through("old");
    pair.register("new");
    pair.lead_through("new");
    pair.reply_arrives("while both names exist");
    let removed = pair.ok(&["node", "remove", "new"]);
    assert_eq!(
        (&removed["status"], pair.names()),
        (&json!("removed"), vec!["old".to_string()])
    );
    pair.reply_arrives("after the second name is gone");
}

#[test]
fn removing_the_last_name_ends_the_reply_connection() {
    for order in [["new", "old"], ["old", "new"]] {
        let pair = Pair::new("m70-last");
        for name in ["old", "new"] {
            pair.register(name);
            pair.lead_through(name);
        }
        pair.reply_arrives("while both names exist");
        assert!(
            !pair.readers().is_empty(),
            "FIXTURE: a reply connection is open"
        );
        for name in order {
            assert_eq!(pair.ok(&["node", "remove", name])["status"], "removed");
        }
        assert_eq!(
            pair.readers(),
            Vec::<u64>::new(),
            "{order:?}: nothing stays once the last removal returns"
        );
        assert!(pair.names().is_empty());
        pair.host.scout("nobody asked for this");
        std::thread::sleep(Duration::from_secs(5));
        assert_eq!(
            pair.count("nobody asked for this"),
            0,
            "{order:?}: no name, no replies"
        );
        assert!(pair.readers().is_empty(), "{order:?}");
    }
}

// ---- RC-2850 ----

#[test]
fn an_unreadable_mailbox_there_is_said_and_loses_no_reply() {
    let pair = Pair::new("m70-unread");
    pair.register("mini");
    // The team already has a mailbox, with a reply nobody has collected yet.
    body(
        &pair.run(&[
            "claim-leader",
            "--team",
            "alpha",
            "--node",
            "mini",
            "--json",
        ]),
        0,
    );
    pair.reply_arrives("collected");
    pair.ok(&["node", "remove", "mini"]);
    pair.register("mini");
    pair.host.scout("waiting");
    let log = pair.far_log();
    let mode = |bits| fs::set_permissions(&log, fs::Permissions::from_mode(bits)).unwrap();

    mode(0o000);
    let claim = ["claim-leader", "--team", "alpha", "--node", "mini"];
    let human = pair.run(&claim);
    let receipt = pair.run(&[&claim[..], &["--json"]].concat());
    let sent = pair.run(&[
        "send", "scout", "go on", "--team", "alpha", "--node", "mini", "--json",
    ]);
    let listed = pair.run(&[
        "inbox", "leader", "--team", "alpha", "--node", "mini", "--json",
    ]);
    mode(0o600);
    println!("FACTS unreadable claim: {}", show(&human));
    println!("FACTS unreadable claim --json: {}", show(&receipt));
    println!("FACTS unreadable send --json: {}", show(&sent));
    println!("FACTS unreadable inbox --json: {}", show(&listed));

    let receipt = body(&receipt, 0);
    assert!(
        receipt.get("replies").is_none(),
        "no promise that cannot be kept: {receipt}"
    );
    let note = receipt["reply_note"]
        .as_str()
        .unwrap_or_else(|| panic!("the leader is told: {receipt}"));
    assert!(
        show(&human).contains(note),
        "a person sees the same: {}",
        show(&human)
    );
    assert!(
        !listed.status.success(),
        "reading it by hand fails openly: {}",
        show(&listed)
    );

    // Once the mailbox can be read again, the reply is there by hand and by itself.
    let there = pair.ok(&[
        "inbox", "leader", "--team", "alpha", "--node", "mini", "-n", "10",
    ]);
    assert!(
        there.to_string().contains("waiting"),
        "nothing was lost: {there}"
    );
    pair.lead_through("mini");
    assert!(
        within(PATIENCE, || pair.count("waiting") == 1),
        "{:?}",
        pair.mailbox()
    );
    pair.reply_arrives("and it goes on");
}

#[test]
fn a_mailbox_that_becomes_unreadable_while_replies_flow_is_reported_and_recovers() {
    let pair = Pair::new("m70-break");
    pair.register("mini");
    pair.lead_through("mini");
    pair.reply_arrives("before");
    let log = pair.far_log();
    let mode = |bits| fs::set_permissions(&log, fs::Permissions::from_mode(bits)).unwrap();

    let before = pair.mailbox().len();
    mode(0o000);
    let told = within(PATIENCE, || pair.mailbox().len() > before);
    let lost = pair.host.env.run_cli(
        &pair.host.ws,
        &["send", "leader", "refused", "--team", "alpha", "--json"],
    );
    mode(0o600);
    println!(
        "FACTS broken while flowing: told={told} last={:?}",
        pair.mailbox().last().map(|row| &row["content"])
    );
    println!(
        "FACTS broken while flowing, the member's send: {}",
        show(&lost)
    );
    assert!(
        told,
        "the leader learns that replies stopped: {:?}",
        pair.mailbox()
    );

    pair.host.scout("after");
    let sent = pair.ok(&[
        "send", "scout", "go on", "--team", "alpha", "--node", "mini",
    ]);
    assert_eq!(sent["replies"], "auto", "{sent}");
    assert!(
        within(PATIENCE, || pair.count("after") == 1),
        "{:?}",
        pair.mailbox()
    );
}
