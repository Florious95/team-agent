//! Any external agent CLI running in a live tmux pane can lead a team through
//! the public `claim-leader` command: no native adapter, no
//! `TEAM_AGENT_LEADER_PROVIDER`. Refusals stay keyed on the pane (outside tmux,
//! not live, a worker's pane, a live leader elsewhere), never on the name of
//! the program running in it.
//!
//! HF-1 (#571): a live leader whose team has stopped re-claims into its own new
//! `leader-<16 hex>` team, is listed `LIVE` and is reachable at that address;
//! every successful claim records how its provider was decided
//! (`provider_attribution`).

#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "support/hermetic.rs"]
mod hermetic;

use hermetic::HermeticTestEnv;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const TEAM: &str = "current";

#[test]
#[serial_test::serial(env)]
fn external_cli_pane_claims_a_vacant_team_and_is_the_leader_delivery_target() {
    if std::env::args().next_back().as_deref() == Some("generic-pane-driver") {
        run_pane_driver();
    }
    let hermetic = HermeticTestEnv::enter("generic-cli-vacant");
    let ws = hermetic.workspace("claim");
    let caller = RealGenericPane::start(&hermetic, &ws, "aider");
    seed_team(&ws, &caller, json!({}));
    let claim = caller.claim(&ws, Some(TEAM), false);
    assert_eq!(
        claim.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&claim.stdout)
    );
    let value = json_output(&claim);
    assert_eq!(value["ok"], json!(true), "value={value}");
    assert_eq!(value["status"], json!("claimed"), "value={value}");

    // The recorded provider selects a dialect; the observed command stays honest.
    let team = team_state(&ws);
    assert_eq!(team["leader_receiver"]["pane_id"], json!(caller.pane));
    assert_eq!(team["leader_receiver"]["status"], json!("attached"));
    assert_eq!(team["leader_receiver"]["provider"], json!("claude"));
    assert_eq!(
        team["leader_receiver"]["pane_current_command"],
        json!("aider")
    );
    assert_eq!(team["team_owner"]["pane_id"], json!(caller.pane));

    // `send leader` addresses that pane with buffered paste and a single Enter.
    let leader = leader_endpoint(&ws);
    assert_eq!(
        (leader.pane_id.as_str(), leader.dialect.as_str()),
        (caller.pane.as_str(), "claude")
    );
    assert_eq!(leader.socket, caller.socket.to_str().unwrap());

    // Even a full copy of the native locator and UUID cannot renew this
    // binding from a process outside the pane.
    let uuid = team["team_owner"]["leader_session_uuid"].as_str().unwrap();
    let tmux = std::fs::read_to_string(ws.join("native-tmux")).unwrap();
    let copied = hermetic.run_cli_env(
        &ws,
        &["claim-leader", "--team", TEAM, "--confirm", "--json"],
        &[
            ("TMUX", &tmux),
            ("TMUX_PANE", &caller.pane),
            ("TEAM_AGENT_LEADER_SESSION_UUID", uuid),
            ("TEAM_AGENT_LEADER_SESSION_UUID_OVERRIDE", uuid),
        ],
    );
    assert_eq!(copied.status.code(), Some(1));
    assert_eq!(json_output(&copied)["reason"], "caller_pane_not_live");
    assert_eq!(team_state(&ws), team);

    // Re-running the claim from the same pane is a renewal, not a takeover.
    let again = caller.claim(&ws, Some(TEAM), false);
    assert_eq!(json_output(&again)["ok"], json!(true));
    assert_eq!(
        team_state(&ws)["leader_receiver"]["pane_id"],
        json!(caller.pane)
    );
    assert_eq!(
        team_state(&ws)["team_owner"]["owner_epoch"],
        team["team_owner"]["owner_epoch"]
    );
    assert_eq!(
        team_state(&ws)["team_owner"]["leader_session_uuid"],
        team["team_owner"]["leader_session_uuid"]
    );
}

#[test]
#[serial_test::serial(env)]
fn native_provider_pane_is_never_downgraded_to_the_generic_dialect() {
    let hermetic = HermeticTestEnv::enter("generic-cli-native");
    let ws = hermetic.workspace("claim");
    let caller = RealGenericPane::start(&hermetic, &ws, "codex");
    seed_team(&ws, &caller, json!({}));
    let claim = caller.claim(&ws, Some(TEAM), false);
    assert_eq!(json_output(&claim)["ok"], json!(true));
    assert_eq!(
        team_state(&ws)["leader_receiver"]["provider"],
        json!("codex")
    );
    assert_eq!(leader_endpoint(&ws).dialect, "codex");
}

#[test]
#[serial_test::serial(env)]
fn claim_outside_tmux_or_from_a_pane_that_is_not_live_is_still_refused() {
    let hermetic = HermeticTestEnv::enter("generic-cli-no-pane");
    let ws = hermetic.workspace("claim");
    let caller = RealGenericPane::start(&hermetic, &ws, "aider");
    seed_team(&ws, &caller, json!({}));
    let args = ["claim-leader", "--team", TEAM, "--confirm", "--json"];
    let outside = hermetic.run_cli(&ws, &args);
    assert_eq!(outside.status.code(), Some(1));
    assert_eq!(
        json_output(&outside)["reason"],
        json!("caller_pane_missing")
    );

    let address = format!("{},0,0", caller.socket.display());
    let gone = hermetic.run_cli_env(&ws, &args, &[("TMUX", &address), ("TMUX_PANE", "%7")]);
    assert_eq!(gone.status.code(), Some(1));
    assert_eq!(json_output(&gone)["reason"], json!("caller_pane_not_live"));

    assert!(team_state(&ws).get("team_owner").is_none());
    assert!(team_state(&ws).get("leader_receiver").is_none());
}

#[test]
#[serial_test::serial(env)]
fn worker_pane_cannot_take_the_leader_seat_even_with_confirm() {
    let hermetic = HermeticTestEnv::enter("generic-cli-worker");
    // The worker's own CLI may be unattributed too: the fence is the pane, not the binary.
    for command in ["aider", "claude"] {
        let ws = hermetic.workspace(command);
        let caller = RealGenericPane::start(&hermetic, &ws, command);
        caller.bind_other_leader(
            &ws,
            json!({"worker": {"pane_id": caller.pane, "status": "running",
            "pane_pid": caller.pid, "pane_birth_identity": caller.birth, "owner_team_id": TEAM,
            "provider": "claude", "native_endpoint": caller.socket}}),
        );
        let before = team_state(&ws);
        let claim = caller.claim(&ws, Some(TEAM), true);
        assert_eq!(claim.status.code(), Some(1), "{command}");
        let value = json_output(&claim);
        assert_eq!(
            value["reason"],
            json!("caller_not_leader_shaped"),
            "{command}: {value}"
        );
        let after = team_state(&ws);
        assert_eq!(after["team_owner"], before["team_owner"]);
        assert_eq!(after["leader_receiver"], before["leader_receiver"]);
    }
}

#[test]
#[serial_test::serial(env)]
fn live_leader_on_another_terminal_is_replaced_only_with_confirm() {
    let hermetic = HermeticTestEnv::enter("generic-cli-preempt");
    let ws = hermetic.workspace("claim");
    let caller = RealGenericPane::start(&hermetic, &ws, "aider");
    caller.bind_other_leader(&ws, json!({}));
    let before = team_state(&ws);
    let refused = caller.claim(&ws, Some(TEAM), false);
    assert_eq!(refused.status.code(), Some(1));
    assert_eq!(
        json_output(&refused)["reason"],
        json!("force_confirm_required")
    );
    assert_eq!(team_state(&ws)["team_owner"], before["team_owner"]);
    assert_eq!(
        team_state(&ws)["leader_receiver"],
        before["leader_receiver"]
    );

    let taken = caller.claim(&ws, Some(TEAM), true);
    assert_eq!(json_output(&taken)["ok"], json!(true));
    let after = team_state(&ws);
    assert_eq!(after["leader_receiver"]["pane_id"], json!(caller.pane));
    assert_eq!(after["leader_receiver"]["provider"], json!("claude"));
    assert_eq!(after["team_owner"]["pane_id"], json!(caller.pane));
    assert!(
        after["team_owner"]["owner_epoch"].as_u64() > before["team_owner"]["owner_epoch"].as_u64()
    );
    assert_eq!(json_output(&taken)["reason"], "confirmed_takeover");
    let uuid = after["team_owner"]["leader_session_uuid"].as_str().unwrap();
    assert!(!uuid.is_empty());
    assert_eq!(after["leader_receiver"]["leader_session_uuid"], uuid);
    assert_ne!(uuid, before["team_owner"]["leader_session_uuid"]);
}

// ── HF-1 (#571): re-claim after stop, and provider attribution ──────────────

/// The quick-started team has stopped (`team-agent stop` writes `shutdown` and
/// clears the receiver); the leader pane stays open. `owner`: the old owner row
/// the stop leaves behind (`false`: a stopped team with no owner row).
fn stopped_team_led_from(caller: &RealGenericPane, owner: bool) -> Value {
    json!({
        "status": "shutdown",
        "tmux_socket": caller.socket,
        "team_owner": owner.then(|| json!({"pane_id": caller.pane, "owner_epoch": 1,
            "pane_pid": caller.pid, "pane_birth_identity": caller.birth,
            "provider": "claude", "leader_session_uuid": "stopped-team-owner",
            "claimed_via": "quick-start", "tmux_socket": caller.socket})),
        "leader_receiver": Value::Null
    })
}

fn is_leader_team_key(key: &str) -> bool {
    key.strip_prefix("leader-").is_some_and(|hex| {
        hex.len() == 16
            && hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

fn full_state(ws: &Path) -> Value {
    team_agent::direct_delivery::snapshot(ws).unwrap()
}

fn team_keys(state: &Value) -> Vec<String> {
    state["teams"]
        .as_object()
        .map(|teams| teams.keys().cloned().collect())
        .unwrap_or_default()
}

#[test]
#[serial_test::serial(env)]
fn hf1_571_claim_without_team_on_a_stopped_team_allocates_its_own_leader_team() {
    let hermetic = HermeticTestEnv::enter("generic-cli-reclaim");
    for (tag, owner) in [("owner-row-kept", true), ("no-owner-row", false)] {
        let ws = hermetic.workspace(tag);
        let caller = RealGenericPane::start(&hermetic, &ws, "aider");
        seed_team(&ws, &caller, stopped_team_led_from(&caller, owner));
        reclaim_allocates_a_leader_team(&caller, &ws, tag);
    }
}

fn reclaim_allocates_a_leader_team(caller: &RealGenericPane, ws: &Path, tag: &str) {
    let before = full_state(ws);
    let claim = caller.claim(ws, None, false);
    let value = json_output(&claim);
    let resolved = value["resolved_team"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(
        claim.status.code() == Some(0)
            && value["status"] == json!("claimed")
            && value["reason"] == json!("vacant_acquired")
            && is_leader_team_key(&resolved),
        "claim L2 (#571): claim-leader without --team whose resolved team is terminal (status shutdown) must allocate a new leader team and answer status claimed, reason vacant_acquired, resolved_team leader-<16 hex> ({tag}); got exit {:?}: {value}",
        claim.status.code()
    );

    let after = full_state(ws);
    assert_eq!(
        after["teams"][TEAM], before["teams"][TEAM],
        "claim L2 (#571): the terminal team and its records are not changed by the re-claim"
    );
    let team = &after["teams"][resolved.as_str()];
    let receiver = &team["leader_receiver"];
    assert_eq!(
        (
            receiver["pane_id"].clone(),
            receiver["status"].clone(),
            receiver["provider"].clone()
        ),
        (json!(caller.pane), json!("attached"), json!("claude")),
        "claim L2 (#571): the new leader team binds the caller pane as a vacant team: {team}"
    );
    assert_eq!(
        receiver["pane_current_command"],
        json!("aider"),
        "claim L2: the pane command stays honest: {team}"
    );
    assert_eq!(
        team["team_owner"]["pane_id"],
        json!(caller.pane),
        "claim L2 (#571): the new team's owner is the caller: {team}"
    );
    for record in ["leader_receiver", "team_owner"] {
        assert_eq!(
            team[record]["provider_attribution"], json!("generic_external_cli"),
            "claim L2 (#571): a pane accepted as a generic external CLI writes provider_attribution generic_external_cli into the new {record}: {team}"
        );
    }
}

#[test]
#[serial_test::serial(env)]
fn hf1_571_generic_claim_records_generic_external_cli_attribution() {
    let hermetic = HermeticTestEnv::enter("generic-cli-attribution");
    let ws = hermetic.workspace("claim");
    let caller = RealGenericPane::start(&hermetic, &ws, "aider");
    seed_team(&ws, &caller, json!({}));
    let claim = caller.claim(&ws, Some(TEAM), false);
    assert_eq!(
        json_output(&claim)["ok"],
        json!(true),
        "fixture: a vacant team is claimed"
    );
    let team = team_state(&ws);
    for record in ["leader_receiver", "team_owner"] {
        assert_eq!(
            team[record]["provider_attribution"], json!("generic_external_cli"),
            "claim L2 (#571): every successful claim writes provider_attribution; a pane accepted as a generic external CLI writes generic_external_cli into {record}: {team}"
        );
    }
}

#[test]
#[serial_test::serial(env)]
fn hf1_571_adapted_provider_claim_records_attributed() {
    let hermetic = HermeticTestEnv::enter("generic-cli-attributed");
    let ws = hermetic.workspace("claim");
    let caller = RealGenericPane::start(&hermetic, &ws, "codex");
    seed_team(&ws, &caller, json!({}));
    let claim = caller.claim(&ws, Some(TEAM), false);
    assert_eq!(
        json_output(&claim)["ok"],
        json!(true),
        "fixture: a vacant team is claimed"
    );
    let team = team_state(&ws);
    assert_eq!(team["leader_receiver"]["provider"], json!("codex"));
    for record in ["leader_receiver", "team_owner"] {
        assert_eq!(
            team[record]["provider_attribution"], json!("attributed"),
            "claim L2 (#571): a pane attributed to an adapted provider writes provider_attribution attributed into {record}: {team}"
        );
    }
}

#[test]
#[serial_test::serial(env)]
fn m34_an_agy_or_antigravity_pane_claims_as_the_attributed_agy_leader_not_a_generic_cli() {
    let hermetic = HermeticTestEnv::enter("agy-cli-attributed");
    for command in ["agy", "antigravity"] {
        let ws = hermetic.workspace(command);
        let caller = RealGenericPane::start(&hermetic, &ws, command);
        seed_team(&ws, &caller, json!({}));
        let claim = caller.claim(&ws, Some(TEAM), false);
        assert_eq!(json_output(&claim)["ok"], json!(true), "{command}: {}", String::from_utf8_lossy(&claim.stdout));
        let team = team_state(&ws);
        assert_eq!(team["leader_receiver"]["provider"], json!("agy"), "{command}: {team}");
        assert_eq!(team["leader_receiver"]["pane_current_command"], json!(command));
        for record in ["leader_receiver", "team_owner"] {
            assert_eq!(team[record]["provider_attribution"], json!("attributed"), "{command} {record}: {team}");
        }
        // Replies reach it as one bracketed paste and one Enter after 100 ms (dialect `agy`).
        assert_eq!(leader_endpoint(&ws).dialect, "agy", "{command}");
    }
}

#[test]
#[serial_test::serial(env)]
fn hf1_571_renewal_of_a_legacy_record_without_attribution_records_generic_external_cli() {
    let hermetic = HermeticTestEnv::enter("generic-cli-legacy-renewal");
    let ws = hermetic.workspace("claim");
    let caller = RealGenericPane::start(&hermetic, &ws, "bash");
    // A binding written before HF-1: provider recorded, no provider_attribution.
    seed_team(
        &ws,
        &caller,
        json!({
            "team_owner": {"pane_id": caller.pane, "pane_pid": caller.pid, "pane_birth_identity": caller.birth, "owner_epoch": 1, "provider": "codex",
                "leader_session_uuid": "legacy"},
            "leader_receiver": {"status": "attached", "pane_id": caller.pane, "pane_pid": caller.pid, "pane_birth_identity": caller.birth, "owner_epoch": 1,
                "provider": "codex", "tmux_socket": caller.socket, "leader_session_uuid": "legacy"}
        }),
    );

    // A shell wrapper is not attributable by itself: the recorded provider is retained.
    let claim = caller.claim(&ws, Some(TEAM), false);
    let value = json_output(&claim);
    assert_eq!(
        value["ok"],
        json!(true),
        "fixture: renewal from the bound pane: {value}"
    );
    let team = team_state(&ws);
    assert_eq!(
        team["leader_receiver"]["provider"],
        json!("codex"),
        "claim L2: the recorded provider is retained: {team}"
    );
    for record in ["leader_receiver", "team_owner"] {
        assert_eq!(
            team[record]["provider_attribution"], json!("generic_external_cli"),
            "claim L2 (#571): a retained record without provider_attribution is written as generic_external_cli in {record}: {team}"
        );
    }
}

#[test]
#[serial_test::serial(env)]
fn hf1_571_explicit_team_on_a_stopped_team_keeps_binding_that_team() {
    let hermetic = HermeticTestEnv::enter("generic-cli-explicit-stopped");
    let ws = hermetic.workspace("claim");
    let caller = RealGenericPane::start(&hermetic, &ws, "aider");
    seed_team(&ws, &caller, stopped_team_led_from(&caller, false));
    let claim = caller.claim(&ws, Some(TEAM), false);
    let value = json_output(&claim);
    assert_eq!(
        value["ok"],
        json!(true),
        "claim L2: explicit --team keeps today's behaviour: {value}"
    );
    assert_eq!(
        value["resolved_team"],
        json!(TEAM),
        "claim L2: explicit --team resolves to that team: {value}"
    );
    let after = full_state(&ws);
    assert_eq!(
        team_keys(&after),
        vec![TEAM.to_string()],
        "claim L2: explicit --team never allocates a leader- team: {after}"
    );
    assert_eq!(
        after["teams"][TEAM]["leader_receiver"]["pane_id"],
        json!(caller.pane)
    );
}

#[test]
#[serial_test::serial(env)]
fn hf1_571_claim_without_team_on_a_live_team_never_allocates() {
    let hermetic = HermeticTestEnv::enter("generic-cli-no-team-live");
    let ws = hermetic.workspace("claim");
    let caller = RealGenericPane::start(&hermetic, &ws, "aider");
    seed_team(&ws, &caller, json!({}));
    let claim = caller.claim(&ws, None, false);
    assert_eq!(json_output(&claim)["ok"], json!(true));
    let after = full_state(&ws);
    assert_eq!(
        team_keys(&after),
        vec![TEAM.to_string()],
        "claim L2: only a terminal team triggers allocation: {after}"
    );
    assert_eq!(
        after["teams"][TEAM]["leader_receiver"]["pane_id"],
        json!(caller.pane)
    );

    // The confirm rule still holds for a generic claim without --team.
    let ws = hermetic.workspace("claim-preempt");
    let caller = RealGenericPane::start(&hermetic, &ws, "aider");
    caller.bind_other_leader(&ws, json!({}));
    let before = full_state(&ws);
    let refused = caller.claim(&ws, None, false);
    assert_eq!(refused.status.code(), Some(1));
    assert_eq!(
        json_output(&refused)["reason"],
        json!("force_confirm_required")
    );
    assert_eq!(
        full_state(&ws)["teams"],
        before["teams"],
        "claim L2: a refused claim writes nothing"
    );
}

/// A named CLI stand-in runs the test's fixed claim command in its own pane.
/// Delivered messages are terminal input, never shell commands.
struct RealGenericPane {
    tmux: PathBuf,
    socket: PathBuf,
    pane: String,
    pid: u32,
    birth: String,
}

fn run_pane_driver() -> ! {
    use std::os::unix::process::ExitStatusExt;
    std::fs::write("native-tmux", std::env::var("TMUX").unwrap()).unwrap();
    for input in std::io::stdin().lines() {
        if input.unwrap() != "run-claim" {
            continue;
        }
        let args: Vec<String> = serde_json::from_slice(&std::fs::read("args").unwrap()).unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_team-agent"))
            .args(["claim-leader", "--json"])
            .args(args)
            .output()
            .unwrap();
        std::fs::write("claim.out", output.stdout).unwrap();
        std::fs::write("claim.err", output.stderr).unwrap();
        std::fs::write("rc.tmp", output.status.into_raw().to_string()).unwrap();
        std::fs::rename("rc.tmp", "rc").unwrap();
    }
    std::process::exit(0);
}

impl RealGenericPane {
    fn start(hermetic: &HermeticTestEnv, ws: &Path, command: &str) -> Self {
        let socket = hermetic::short_tmux_socket(command);
        let fixture = Self::spawn(ws, command, socket, &["new-session", "-s", "team-current"]);
        hermetic.register_owned_tmux_socket(&fixture.socket);
        fixture
    }

    fn spawn(ws: &Path, command: &str, socket: PathBuf, operation: &[&str]) -> Self {
        let tmux = hermetic::fixture_tmux_binary();
        let stub = ws.join(command);
        std::fs::copy(std::env::current_exe().unwrap(), &stub).unwrap();
        let out = Command::new(&tmux)
            .arg("-S")
            .arg(&socket)
            .args(["-f", "/dev/null"])
            .args(operation)
            .args(["-d", "-c"])
            .arg(ws)
            .args(["-P", "-F", "#{pane_id} #{pane_pid}"])
            .arg(stub)
            .args([
                "--exact",
                "external_cli_pane_claims_a_vacant_team_and_is_the_leader_delivery_target",
                "--nocapture",
                "--",
                "generic-pane-driver",
            ])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "fixture: start the generic leader pane: {out:?}"
        );
        let text = String::from_utf8(out.stdout).unwrap();
        let (pane, pid) = text.trim().split_once(' ').unwrap();
        let pid = pid.parse().unwrap();
        let birth = team_agent_contract::host::process::process_birth_identity(pid).unwrap();
        Self {
            tmux,
            socket,
            pane: pane.to_string(),
            pid,
            birth,
        }
    }

    fn bind_other_leader(&self, ws: &Path, agents: Value) {
        let owner = Self::spawn(
            ws,
            "codex",
            self.socket.clone(),
            &["new-window", "-t", "team-current"],
        );
        seed_team(ws, self, json!({"agents": agents}));
        let claim = owner.claim(ws, Some(TEAM), false);
        let receipt = json_output(&claim);
        assert!(claim.status.success() && receipt["ok"] == true, "{receipt}");
        let before = team_state(ws);
        assert_eq!(before["team_owner"]["pane_id"], owner.pane);
        assert_eq!(before["leader_receiver"]["pane_pid"], owner.pid);
        assert_eq!(
            before["leader_receiver"]["pane_birth_identity"],
            owner.birth
        );
        assert_eq!(before["team_owner"]["provider"], "codex");
        let uuid = before["team_owner"]["leader_session_uuid"]
            .as_str()
            .unwrap();
        assert!(!uuid.is_empty());
        assert_eq!(before["leader_receiver"]["leader_session_uuid"], uuid);
    }

    fn capture(&self) -> String {
        let out = Command::new(&self.tmux)
            .arg("-S")
            .arg(&self.socket)
            .args(["capture-pane", "-p", "-J", "-t", &self.pane])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn claim(&self, ws: &Path, team: Option<&str>, confirm: bool) -> Output {
        use std::os::unix::process::ExitStatusExt;
        let mut args = Vec::new();
        if let Some(team) = team {
            args.extend(["--team", team]);
        }
        if confirm {
            args.push("--confirm");
        }
        std::fs::write(ws.join("args"), serde_json::to_vec(&args).unwrap()).unwrap();
        let rc = ws.join("rc");
        if rc.exists() {
            std::fs::remove_file(&rc).unwrap();
        }
        let sent = Command::new(&self.tmux)
            .arg("-S")
            .arg(&self.socket)
            .args(["send-keys", "-t", &self.pane, "run-claim", "Enter"])
            .output()
            .unwrap();
        assert!(sent.status.success(), "{sent:?}");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !rc.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "claim timed out: {}",
                self.capture()
            );
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        let code = std::fs::read_to_string(rc)
            .unwrap()
            .trim()
            .parse::<i32>()
            .unwrap();
        Output {
            status: std::process::ExitStatus::from_raw(code),
            stdout: std::fs::read(ws.join("claim.out")).unwrap(),
            stderr: std::fs::read(ws.join("claim.err")).unwrap(),
        }
    }
}

fn leader_inbox_text(ws: &Path, team: &str) -> String {
    std::fs::read_dir(ws.join(".team/inbox").join(team).join("leader"))
        .map(|entries| {
            entries
                .flatten()
                .filter(|e| e.path().extension().is_some_and(|x| x == "jsonl"))
                .map(|e| std::fs::read_to_string(e.path()).unwrap_or_default())
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

#[test]
#[serial_test::serial(env)]
fn hf1_571_reclaimed_generic_leader_is_listed_live_and_reachable_at_its_new_address() {
    let hermetic = HermeticTestEnv::enter("generic-cli-reclaim-live");
    let ws = hermetic.workspace("reclaim");
    let leader = RealGenericPane::start(&hermetic, &ws, "aider");
    let socket = leader.socket.display().to_string();
    team_agent::state::persist::save_runtime_state(&ws, &json!({
        "active_team_key": TEAM,
        "tmux_socket": socket,
        "team_dir": ws.to_string_lossy(),
        "teams": {TEAM: {
            "status": "shutdown", "tmux_socket": socket, "team_dir": ws.to_string_lossy(), "agents": {},
            "team_owner": {"pane_id": leader.pane, "owner_epoch": 1, "provider": "claude",
                "pane_pid": leader.pid, "pane_birth_identity": leader.birth,
                "leader_session_uuid": "stopped-team-owner", "claimed_via": "quick-start", "tmux_socket": socket},
            "leader_receiver": Value::Null
        }}
    })).unwrap();

    let claim = leader.claim(&ws, None, false);
    let claim_text = format!(
        "exit {:?}: {} {}",
        claim.status.code(),
        String::from_utf8_lossy(&claim.stdout),
        String::from_utf8_lossy(&claim.stderr)
    );

    let listing = hermetic.run_cli(
        &ws,
        &["leaders", "--json", "--workspace", ws.to_str().unwrap()],
    );
    assert_eq!(
        listing.status.code(),
        Some(0),
        "leaders must exit 0: {listing:?}"
    );
    let listing: Value = serde_json::from_slice(&listing.stdout).unwrap();
    let live: Vec<&Value> = listing["leaders"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|row| row["status"] == json!("LIVE"))
        .collect();
    let new_team = live.iter().find_map(|row| {
        row["team_key"]
            .as_str()
            .filter(|key| is_leader_team_key(key))
    });
    assert!(
        live.len() == 1 && new_team.is_some(),
        "claim L2 + leaders L2 (#571): after claim-leader without --team from a live generic CLI pane whose team stopped, `leaders --json --workspace` must list exactly one LIVE row, for a new leader-<16 hex> team; claim {claim_text}; leaders {listing}"
    );
    let new_team = new_team.unwrap().to_string();
    let row = live[0];
    let receiver = full_state(&ws)["teams"][new_team.as_str()]["leader_receiver"].clone();
    assert_eq!(
        row["pane_id"],
        json!(leader.pane),
        "leaders L2: the row is the leader's own pane: {row}"
    );
    assert_eq!(
        row["provider"],
        json!("claude"),
        "leaders L2: provider is the delivery dialect: {row}"
    );
    assert_eq!(
        row["provider_attribution"],
        json!("generic_external_cli"),
        "leaders L2 (#571): the row carries provider_attribution from the receiver record: {row}"
    );
    assert!(
        !receiver["pane_current_command"].is_null() && row["pane_current_command"] == receiver["pane_current_command"],
        "leaders L2 (#571): the row carries pane_current_command from the receiver record ({}): {row}",
        receiver["pane_current_command"]
    );

    let token = "HF1-571-BACK-ONLINE";
    let address = format!("{}::{new_team}/leader", ws.display());
    let send = hermetic.run_cli(&ws, &["send", &address, token, "--json"]);
    let receipt: Value = serde_json::from_slice(&send.stdout).unwrap_or(Value::Null);
    assert_eq!(
        receipt["ok"],
        json!(true),
        "each-live-leader L2 (#571): a send to {address} succeeds: {send:?}"
    );
    assert!(
        leader_inbox_text(&ws, &new_team).contains(token),
        "each-live-leader L2 (#571): the send is stored in the new team's leader inbox"
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while !leader.capture().contains(token) && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    assert!(
        leader.capture().contains(token),
        "claim L2 (#571): the message is typed into the leader pane: {}",
        leader.capture()
    );
}

fn seed_team(ws: &Path, caller: &RealGenericPane, binding: Value) {
    let mut team = json!({
        "status": "alive",
        "tmux_socket": caller.socket,
        "session_name": "team-current",
        "team_dir": ws.to_string_lossy(),
        "agents": {}
    });
    for (key, value) in binding.as_object().unwrap() {
        team[key] = value.clone();
    }
    team_agent::state::persist::save_runtime_state(
        ws,
        &json!({
            "active_team_key": TEAM,
            "tmux_socket": caller.socket,
            "session_name": "team-current",
            "team_dir": ws.to_string_lossy(),
            "teams": {TEAM: team}
        }),
    )
    .unwrap();
}

fn team_state(ws: &Path) -> Value {
    team_agent::direct_delivery::snapshot(ws).unwrap()["teams"][TEAM].clone()
}

fn leader_endpoint(ws: &Path) -> team_agent::direct_delivery::Endpoint {
    team_agent::direct_delivery::directory(ws, Some(TEAM))
        .unwrap()
        .endpoint("leader")
        .unwrap()
}

fn json_output(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "claim-leader output must be JSON: {error}; stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    })
}
