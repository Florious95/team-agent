// r6-hermetic-static-guard: real-machine isolation. Every claim runs the real CLI in HermeticTestEnv's own
// caller pane, with a private HOME, TMUX_TMPDIR and registry; TEAM_AGENT_WORKSPACE is never inherited. The
// deleted workspaces are names that never existed. No model is called.
//! M75: a leader binding removes the registrations whose temporary workspace is gone, and no others.
//!
//! - Only a workspace strictly under /tmp, /var/tmp or /var/folders (or the same under /private) that is
//!   certainly absent is swept. Its parent folder may be gone too. Nothing else is removed without `--prune`.
//! - The bytes and the absence are checked again under the registry lock. A busy lock leaves the entry to the
//!   next binding and changes nothing about this one.
//! - Reading never sweeps.
//!
//! `r_*` cases are RED before the change; `g_*` cases are guards that are green before and after it.
#![cfg(unix)]
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

#[allow(dead_code)]
#[path = "../src/app_server_test_support.rs"]
mod app_server_test_support;
#[path = "support/hermetic.rs"]
mod hermetic_guard;

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use serial_test::serial;
use sha2::{Digest, Sha256};

use hermetic_guard::{fixture_tmux_binary, short_tmux_socket, HermeticTestEnv};

/// A name no other test or process uses.
fn unique(tag: &str) -> String {
    static N: AtomicU64 = AtomicU64::new(0);
    format!(
        "m75-{tag}-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    )
}

fn hash12(s: &str) -> String {
    Sha256::digest(s.as_bytes())[..6]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

struct Fx {
    env: HermeticTestEnv,
}

impl Fx {
    /// Commands run inside the fixture's own caller pane, which is the leader that claims.
    fn in_pane(tag: &str) -> Self {
        Self::with(HermeticTestEnv::for_subprocess_with_leader(&format!(
            "m75-{tag}"
        )))
    }

    fn with(env: HermeticTestEnv) -> Self {
        std::fs::create_dir_all(env.home().join(".team-agent/leaders")).unwrap();
        Self { env }
    }

    fn registry(&self) -> PathBuf {
        self.env.home().join(".team-agent/leaders")
    }

    /// Registers `team` of the workspace spelled `ws`. The file is named after it, as a binding would.
    fn register(&self, ws: &str, team: &str, channel: Value) -> String {
        let hash = hash12(ws);
        let entry = json!({
            "schema_version": 1, "delivery_name": team, "qualified_name": format!("ws/{team}"),
            "stable_qualified_name": format!("{hash}/{team}"), "aliases": [], "workspace": ws,
            "workspace_hash": hash, "workspace_short": "ws", "team_key": team, "transport_kind": "direct_tmux",
            "channel": channel, "owner_epoch": 1, "attached_at": "2026-12-28T00:00:00Z",
            "updated_at": "2026-12-28T00:00:00Z", "source": "claim-leader", "status": "attached"
        });
        let name = format!("{hash}__{team}.json");
        std::fs::write(
            self.registry().join(&name),
            serde_json::to_vec_pretty(&entry).unwrap(),
        )
        .unwrap();
        name
    }

    /// Entries that are never swept, so that looking through the registry takes a moment.
    fn crowd(&self) {
        for _ in 0..300 {
            self.absent("/tmpfoo");
        }
    }

    /// Registers a workspace that never existed, nor did its parent.
    fn absent(&self, root: &str) -> String {
        self.register(
            &format!("{root}/{}/ws", unique("absent")),
            "left",
            json!({"pane_id": "%1"}),
        )
    }

    /// Every registration file and its bytes.
    fn files(&self) -> BTreeMap<String, Vec<u8>> {
        std::fs::read_dir(self.registry())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
            .map(|path| {
                (
                    path.file_name().unwrap().to_str().unwrap().to_string(),
                    std::fs::read(path).unwrap(),
                )
            })
            .collect()
    }

    fn has(&self, name: &str) -> bool {
        self.registry().join(name).exists()
    }

    /// A workspace whose team `crew` has no leader yet.
    fn workspace(&self, tag: &str) -> PathBuf {
        let ws = self.env.workspace(tag);
        write_state(&ws, "crew", json!({"status": "alive"}));
        ws
    }

    /// Claims `crew` of `ws` from the caller pane.
    fn claim(&self, ws: &Path) -> Output {
        self.env.run_cli_env(
            ws,
            &[
                "claim-leader",
                "--workspace",
                ws.to_str().unwrap(),
                "--team",
                "crew",
                "--confirm",
                "--json",
            ],
            &[],
        )
    }

    /// Claims a new workspace and requires success. Returns it and the receipt.
    #[track_caller]
    fn bind(&self) -> (PathBuf, Value) {
        let ws = self.workspace("bind");
        let receipt = claimed(&self.claim(&ws));
        assert!(
            self.has(&entry_name(&ws)),
            "fixture: the claim registers itself: {receipt:#}"
        );
        (ws, receipt)
    }

    /// Claims a new workspace and, once its own registration is there, takes the registry lock before the
    /// claim has removed `witness`. Runs `held` under that lock until it returns, then waits for the claim.
    fn bind_against<T: Send>(
        &self,
        witness: &str,
        held: impl Fn(&AtomicBool) -> T + Sync,
    ) -> (PathBuf, Value, T) {
        let before = self.files();
        for _ in 0..12 {
            let ws = self.workspace("race");
            let (own, lock_path) = (
                self.registry().join(entry_name(&ws)),
                self.registry().join(".registry.lock"),
            );
            let lock = File::options()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(&lock_path)
                .unwrap();
            let ended = AtomicBool::new(false);
            let (out, seen) = std::thread::scope(|scope| {
                let holder = scope.spawn(|| {
                    let lock = lock;
                    // The registration appears while the claim still holds the lock, so this waits for its release.
                    while !own.exists() {
                        if ended.load(Ordering::SeqCst) {
                            return None;
                        }
                        std::hint::spin_loop();
                    }
                    while lock.try_lock().is_err() {
                        std::hint::spin_loop();
                    }
                    self.has(witness).then(|| held(&ended))
                });
                let out = self.claim(&ws);
                ended.store(true, Ordering::SeqCst);
                (out, holder.join().unwrap())
            });
            let receipt = claimed(&out);
            if let Some(seen) = seen {
                return (ws, receipt, seen);
            }
            // The sweep was over before the lock could be taken: put back what it removed and try again.
            for (name, bytes) in &before {
                std::fs::write(self.registry().join(name), bytes).unwrap();
            }
        }
        panic!("fixture: inconclusive, the registry lock was never free between the registration and the sweep");
    }
}

/// Removes a folder in a real system temp root.
struct Folder(PathBuf);
impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn write_state(ws: &Path, team: &str, record: Value) {
    let mut team_record = json!({"team_key": team, "workspace": ws, "team_dir": ws, "agents": {}});
    for (key, value) in record.as_object().unwrap() {
        team_record[key] = value.clone();
    }
    let state = json!({"active_team_key": team, "team_key": team, "workspace": ws, "team_dir": ws, "agents": {}, "teams": {team: team_record}});
    std::fs::create_dir_all(ws.join(".team/runtime")).unwrap();
    std::fs::write(
        ws.join(".team/runtime/state.json"),
        serde_json::to_vec_pretty(&state).unwrap(),
    )
    .unwrap();
}

fn entry_name(ws: &Path) -> String {
    format!("{}__crew.json", hash12(ws.to_str().unwrap()))
}

#[track_caller]
fn claimed(out: &Output) -> Value {
    let receipt: Value =
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("claim: {e}: {out:?}"));
    assert!(
        out.status.success() && receipt["ok"] == true,
        "the claim succeeds: {receipt:#}\n{out:?}"
    );
    receipt
}

/// The sweep events recorded in `ws`: the `removed` count of each.
fn swept(ws: &Path) -> Vec<Value> {
    let log = std::fs::read_to_string(ws.join(".team/logs/events.jsonl")).unwrap_or_default();
    log.lines()
        .filter(|line| line.contains("\"leader_registry.swept\""))
        .map(|line| serde_json::from_str::<Value>(line).unwrap()["removed"].clone())
        .collect()
}

fn keys(v: &Value) -> BTreeSet<String> {
    v.as_object().unwrap().keys().cloned().collect()
}

// ---- 1. What a binding sweeps ---------------------------------------------------------------------

#[test]
#[serial(env)]
fn r_a_claim_sweeps_deleted_temporary_workspaces_and_nothing_else() {
    let fx = Fx::in_pane("scope");
    let (_, plain) = fx.bind();
    let own = fx.files();

    let roots = [
        "/tmp",
        "/var/tmp",
        "/var/folders",
        "/private/tmp",
        "/private/var/tmp",
        "/private/var/folders",
    ];
    let mut gone: Vec<String> = roots.iter().map(|root| fx.absent(root)).collect();
    // Directly under the root, and with its parent still there.
    gone.push(fx.register(
        &format!("/tmp/{}", unique("direct")),
        "left",
        json!({"pane_id": "%1"}),
    ));
    let parent = fx.env.workspace("parent");
    gone.push(fx.register(
        parent.join("ws").to_str().unwrap(),
        "left",
        json!({"pane_id": "%1"}),
    ));

    // Not provably a deleted temporary workspace.
    let mut kept = vec![
        ("a sibling of /tmp", fx.absent("/tmpfoo")),
        (
            "a sibling of /private/var/folders",
            fx.absent("/private/var/foldersfoo"),
        ),
        ("a path with ..", fx.absent("/tmp/../Volumes")),
        (
            "a path with .. that stays inside",
            fx.absent("/tmp/other/.."),
        ),
        ("a relative path", fx.absent("tmp")),
        ("a volume that may be unmounted", fx.absent("/Volumes")),
        (
            "a deleted folder elsewhere",
            fx.register(
                &format!("/usr/{}", unique("absent")),
                "left",
                json!({"pane_id": "%1"}),
            ),
        ),
    ];
    // Temporary workspaces that are still there.
    let there = |tag: &str| fx.env.workspace(tag);
    kept.push((
        "no state file",
        fx.register(
            there("nostate").to_str().unwrap(),
            "left",
            json!({"pane_id": "%1"}),
        ),
    ));
    let broken = there("badstate");
    std::fs::create_dir_all(broken.join(".team/runtime")).unwrap();
    std::fs::write(broken.join(".team/runtime/state.json"), "{").unwrap();
    kept.push((
        "an unreadable state",
        fx.register(broken.to_str().unwrap(), "left", json!({"pane_id": "%1"})),
    ));
    let link = fx.env.root().join("dangling");
    std::os::unix::fs::symlink("/nowhere", &link).unwrap();
    kept.push((
        "a dangling link",
        fx.register(link.to_str().unwrap(), "left", json!({"pane_id": "%1"})),
    ));
    let socket = short_tmux_socket("m75-sweep");
    let tmux = |args: &[&str]| {
        let out = Command::new(fixture_tmux_binary())
            .arg("-S")
            .arg(&socket)
            .args(["-f", "/dev/null"])
            .args(args)
            .env_remove("TMUX")
            .env_remove("TMUX_PANE")
            .output()
            .unwrap();
        assert!(out.status.success(), "fixture: tmux {args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };
    let pid = tmux(&[
        "new-session",
        "-d",
        "-s",
        "other",
        "-P",
        "-F",
        "#{pane_pid}",
        "sleep",
        "900",
    ]);
    fx.env.register_owned_tmux_socket(&socket);
    let receiver = |pane: &str, epoch: u64| {
        json!({
            "mode": "direct_tmux", "status": "attached", "provider": "codex", "pane_id": pane, "session_name": "other",
            "pane_pid": pid.parse::<u32>().unwrap(), "tmux_socket": socket, "owner_epoch": epoch
        })
    };
    for (what, status, receiver) in [
        ("a live leader", "alive", receiver("%0", 1)),
        ("a dead pane", "alive", receiver("%9999", 1)),
        ("a stopped team", "shutdown", receiver("%0", 1)),
        ("another epoch", "alive", receiver("%0", 5)),
    ] {
        let ws = there("other");
        write_state(
            &ws,
            "left",
            json!({"status": status, "leader_receiver": receiver}),
        );
        kept.push((what, fx.register(ws.to_str().unwrap(), "left", receiver)));
    }
    std::fs::write(fx.registry().join("broken.json"), b"{").unwrap();
    kept.push(("an unreadable entry", "broken.json".into()));
    let before = fx.files();

    let (ws, receipt) = fx.bind();
    let after = fx.files();
    let left: Vec<_> = gone
        .iter()
        .filter(|name| after.contains_key(*name))
        .collect();
    assert!(
        left.is_empty(),
        "every deleted temporary workspace is swept; {} of {} are left",
        left.len(),
        gone.len()
    );
    let lost: Vec<_> = kept
        .iter()
        .filter(|(_, name)| after.get(name) != before.get(name))
        .map(|(what, _)| what)
        .collect();
    assert!(
        lost.is_empty(),
        "swept or changed although it may be needed: {lost:?}"
    );
    assert!(
        own.iter()
            .all(|(name, bytes)| after.get(name) == Some(bytes)),
        "the earlier live binding stays"
    );
    assert_eq!(
        after.len(),
        own.len() + kept.len() + 1,
        "and only the new one is added"
    );
    assert_eq!(
        swept(&ws),
        [json!(gone.len())],
        "one event with the number removed"
    );
    assert_eq!(keys(&receipt), keys(&plain), "the receipt says nothing new");
    assert!(!parent.join("ws").exists(), "nothing is created");

    let (ws, _) = fx.bind();
    assert_eq!(swept(&ws), Vec::<Value>::new(), "nothing removed, no event");
    assert!(kept.iter().all(|(_, name)| fx.has(name)));
}

#[test]
#[serial(env)]
fn r_an_app_server_binding_sweeps_too() {
    let fx = Fx::with(HermeticTestEnv::enter("m75-app"));
    let ws = fx.workspace("app");
    let (gone, kept) = (fx.absent("/tmp"), fx.absent("/tmpfoo"));
    let server = app_server_test_support::FakeAppServer::start(
        "m75-app",
        app_server_test_support::FakeAppServerScript::happy(
            "thread-live",
            "session-live",
            ws.to_str().unwrap(),
        ),
    );
    let out = fx.env.run_cli_env(
        &ws,
        &[
            "attach-app-server-leader",
            "--workspace",
            ws.to_str().unwrap(),
            "--team",
            "crew",
            "--socket",
            server.endpoint(),
            "--thread-id",
            "thread-live",
            "--json",
        ],
        &[],
    );
    claimed(&out);
    assert!(
        fx.has(&entry_name(&ws)),
        "fixture: the binding is registered"
    );
    assert!(!fx.has(&gone), "the deleted temporary workspace is swept");
    assert!(fx.has(&kept));
    assert_eq!(swept(&ws), [json!(1)]);
}

#[test]
#[serial(env)]
fn g_reading_and_rewriting_an_entry_sweep_nothing() {
    use team_agent::leader::registry;
    let fx = Fx::with(HermeticTestEnv::enter("m75-read"));
    let ws = fx.workspace("read");
    write_state(
        &ws,
        "crew",
        json!({"status": "alive", "leader_receiver": {"pane_id": "%1", "provider": "pi", "owner_epoch": 1}}),
    );
    fx.absent("/tmp");
    fx.absent("/private/var/folders");
    let before = fx.files();
    let ws_s = ws.to_str().unwrap();
    for args in [
        &["leaders"][..],
        &["leaders", "--all", "--json"],
        &["leaders", "--stale"],
        &["leaders", "--prune", "--dry-run"],
        &["locate", "--workspace", ws_s, "--json"],
        &["doctor", "--workspace", ws_s, "--json"],
    ] {
        fx.env.run_cli_env(&ws, args, &[]);
        assert_eq!(fx.files(), before, "{args:?}");
    }
    // Delivery refreshes an entry this way, and a caller of the library writes one itself. Neither is a binding.
    registry::register_binding_from_state_best_effort(&ws, Some("crew"), "pi-pane")
        .expect("refresh");
    let entry = registry::build_entry(
        &ws,
        "extra",
        "direct_tmux",
        json!({"pane_id": "%1"}),
        1,
        "test",
        "2026-12-28T00:00:00Z".into(),
    );
    registry::write_entry_best_effort(&entry).expect("write");
    let after = fx.files();
    assert!(
        before.keys().all(|name| after.contains_key(name)),
        "still there: {:?}",
        after.keys()
    );
    assert_eq!((after.len(), swept(&ws)), (before.len() + 2, vec![]));
}

// ---- 2. Races -------------------------------------------------------------------------------------

#[test]
#[serial(env)]
fn r_a_busy_lock_leaves_the_sweep_to_the_next_claim() {
    let fx = Fx::in_pane("busy");
    let (_, plain) = fx.bind();
    fx.crowd();
    let gone = fx.absent("/tmp");
    let (ws, receipt, waited) = fx.bind_against(&gone, |ended| {
        let from = Instant::now();
        while !ended.load(Ordering::SeqCst) && from.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(10));
        }
        from.elapsed()
    });
    assert!(
        waited < Duration::from_secs(8),
        "the claim waits for the lock once, two seconds at most, and ends: {waited:?}"
    );
    assert_eq!(keys(&receipt), keys(&plain), "the receipt is the usual one");
    assert!(fx.has(&gone), "nothing is removed without the lock");
    assert!(fx.has(&entry_name(&ws)), "the binding stays registered");
    assert_eq!(swept(&ws), Vec::<Value>::new());

    let (ws, _) = fx.bind();
    assert!(!fx.has(&gone), "the next claim sweeps it");
    assert_eq!(swept(&ws), [json!(1)]);
}

#[test]
#[serial(env)]
fn r_an_entry_that_changes_before_the_lock_is_kept() {
    let fx = Fx::in_pane("recheck");
    fx.crowd();
    let folder = Folder(PathBuf::from("/tmp").join(unique("back")));
    let back = folder.0.join("ws");
    let recreated = fx.register(back.to_str().unwrap(), "left", json!({"pane_id": "%1"}));
    let (rewritten, gone) = (fx.absent("/tmp"), fx.absent("/tmp"));
    let path = fx.registry().join(&rewritten);
    let mut newer: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    // Its new workspace must be kept, so that a later sweep of the same claim has no reason to remove it.
    newer["workspace"] = json!(format!("/Volumes/{}/ws", unique("absent")));
    let newer = serde_json::to_vec_pretty(&newer).unwrap();
    let (ws, _, ()) = fx.bind_against(&gone, |_| {
        // Time to look at the entries and then wait for the lock.
        std::thread::sleep(Duration::from_millis(500));
        std::fs::create_dir_all(&back).unwrap();
        std::fs::write(&path, &newer).unwrap();
    });
    assert!(
        !fx.has(&gone),
        "the untouched entry is swept once the lock is free"
    );
    assert!(fx.has(&recreated), "its workspace is back");
    assert_eq!(
        std::fs::read(&path).ok(),
        Some(newer),
        "it was written again after it was read"
    );
    assert_eq!(swept(&ws), [json!(1)]);
}

// ---- 3. Why an absent workspace is stale ----------------------------------------------------------

#[test]
#[serial(env)]
fn r_an_absent_workspace_is_removed_or_only_out_of_reach() {
    let fx = Fx::with(HermeticTestEnv::enter("m75-reason"));
    let there = |tag: &str, state: Option<&str>| {
        let ws = fx.env.workspace(tag);
        if let Some(state) = state {
            std::fs::create_dir_all(ws.join(".team/runtime")).unwrap();
            std::fs::write(ws.join(".team/runtime/state.json"), state).unwrap();
        }
        ws.display().to_string()
    };
    let absent = |root: &str| format!("{root}/{}/ws", unique("absent"));
    let mut wrong = Vec::new();
    for (what, ws, reason) in [
        (
            "a temporary folder, parent gone",
            absent("/tmp"),
            "workspace_removed",
        ),
        (
            "a private temporary folder, parent gone",
            absent("/private/var/folders"),
            "workspace_removed",
        ),
        (
            "elsewhere, parent there",
            format!("/usr/{}", unique("absent")),
            "workspace_removed",
        ),
        (
            "a sibling of /tmp, parent gone",
            absent("/tmpfoo"),
            "workspace_no_state",
        ),
        (
            "a volume, parent gone",
            absent("/Volumes"),
            "workspace_no_state",
        ),
        (
            "an unreadable state",
            there("bad", Some("{")),
            "workspace_no_state",
        ),
        ("no state file", there("none", None), "teams_invalid"),
        (
            "a state without teams",
            there("legacy", Some("{\"agents\": {}}")),
            "teams_invalid",
        ),
    ] {
        fx.register(&ws, "left", json!({"pane_id": "%1"}));
        let run = |args: &[&str]| -> Value {
            let out = fx.env.run_cli_env(fx.env.root(), args, &[]);
            serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{args:?}: {e}: {out:?}"))
        };
        let listed = run(&["leaders", "--stale", "--json", "--search", &ws]);
        let preview = run(&["leaders", "--prune", "--dry-run", "--json"]);
        let class = if reason == "workspace_removed" {
            "candidates"
        } else {
            "kept"
        };
        let item = |class: &str| {
            preview["prune"][class]
                .as_array()
                .unwrap()
                .iter()
                .find(|item| item["workspace"] == json!(ws))
                .cloned()
        };
        let got = (
            &listed["leaders"][0]["stale_reason"],
            item(class).map(|item| item["reason"].clone()),
        );
        if got != (&json!(reason), Some(json!(reason))) {
            wrong.push(format!(
                "{what}: expected {reason} under {class}, listed {}, preview {:?} or {:?}",
                got.0,
                item("candidates"),
                item("kept")
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
