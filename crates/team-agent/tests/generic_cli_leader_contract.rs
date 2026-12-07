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

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "support/hermetic.rs"]
mod hermetic;

use hermetic::HermeticTestEnv;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const TEAM: &str = "current";
const CALLER: &str = "%9";
const OWNER: &str = "%5";

#[test]
fn external_cli_pane_claims_a_vacant_team_and_is_the_leader_delivery_target() {
    let hermetic = HermeticTestEnv::enter("generic-cli-vacant");
    let ws = hermetic.workspace("claim");
    seed_team(&ws, json!({}));
    let panes = [(CALLER, "antigravity")];

    let claim = claim_leader(&hermetic, &ws, &panes, Some(CALLER), false);
    assert_eq!(claim.status.code(), Some(0), "{}", String::from_utf8_lossy(&claim.stdout));
    let value = json_output(&claim);
    assert_eq!(value["ok"], json!(true), "value={value}");
    assert_eq!(value["status"], json!("claimed"), "value={value}");

    // The recorded provider selects a dialect; the observed command stays honest.
    let team = team_state(&ws);
    assert_eq!(team["leader_receiver"]["pane_id"], json!(CALLER));
    assert_eq!(team["leader_receiver"]["status"], json!("attached"));
    assert_eq!(team["leader_receiver"]["provider"], json!("claude"));
    assert_eq!(team["leader_receiver"]["pane_current_command"], json!("antigravity"));
    assert_eq!(team["team_owner"]["pane_id"], json!(CALLER));

    // `send leader` addresses that pane with buffered paste and a single Enter.
    let leader = leader_endpoint(&ws);
    assert_eq!((leader.pane_id.as_str(), leader.dialect.as_str()), (CALLER, "claude"));
    assert_eq!(leader.socket, socket(&ws));

    // Re-running the claim from the same pane is a renewal, not a takeover.
    let again = claim_leader(&hermetic, &ws, &panes, Some(CALLER), false);
    assert_eq!(json_output(&again)["ok"], json!(true));
    assert_eq!(team_state(&ws)["leader_receiver"]["pane_id"], json!(CALLER));
}

#[test]
fn native_provider_pane_is_never_downgraded_to_the_generic_dialect() {
    let hermetic = HermeticTestEnv::enter("generic-cli-native");
    let ws = hermetic.workspace("claim");
    seed_team(&ws, json!({}));

    let claim = claim_leader(&hermetic, &ws, &[(CALLER, "codex")], Some(CALLER), false);
    assert_eq!(json_output(&claim)["ok"], json!(true));
    assert_eq!(team_state(&ws)["leader_receiver"]["provider"], json!("codex"));
    assert_eq!(leader_endpoint(&ws).dialect, "codex");
}

#[test]
fn claim_outside_tmux_or_from_a_pane_that_is_not_live_is_still_refused() {
    let hermetic = HermeticTestEnv::enter("generic-cli-no-pane");
    let ws = hermetic.workspace("claim");
    seed_team(&ws, json!({}));
    let panes = [(CALLER, "antigravity")];

    let outside = claim_leader(&hermetic, &ws, &panes, None, true);
    assert_eq!(outside.status.code(), Some(1));
    assert_eq!(json_output(&outside)["reason"], json!("caller_pane_missing"));

    let gone = claim_leader(&hermetic, &ws, &panes, Some("%7"), true);
    assert_eq!(gone.status.code(), Some(1));
    assert_eq!(json_output(&gone)["reason"], json!("caller_pane_not_live"));

    assert!(team_state(&ws).get("team_owner").is_none());
    assert!(team_state(&ws).get("leader_receiver").is_none());
}

#[test]
fn worker_pane_cannot_take_the_leader_seat_even_with_confirm() {
    let hermetic = HermeticTestEnv::enter("generic-cli-worker");
    let ws = hermetic.workspace("claim");
    let mut team = live_leader_elsewhere(&ws);
    team["agents"] = json!({"worker": {"pane_id": CALLER, "status": "running",
        "provider": "claude", "native_endpoint": socket(&ws)}});
    seed_team(&ws, team);
    let before = team_state(&ws);

    // The worker's own CLI may be unattributed too: the fence is the pane, not the binary.
    for command in ["antigravity", "claude"] {
        let panes = [(CALLER, command), (OWNER, "codex")];
        let claim = claim_leader(&hermetic, &ws, &panes, Some(CALLER), true);
        assert_eq!(claim.status.code(), Some(1), "{command}");
        let value = json_output(&claim);
        assert_eq!(value["reason"], json!("caller_not_leader_shaped"), "{command}: {value}");
    }
    let after = team_state(&ws);
    assert_eq!(after["team_owner"], before["team_owner"]);
    assert_eq!(after["leader_receiver"], before["leader_receiver"]);
}

#[test]
fn live_leader_on_another_terminal_is_replaced_only_with_confirm() {
    let hermetic = HermeticTestEnv::enter("generic-cli-preempt");
    let ws = hermetic.workspace("claim");
    seed_team(&ws, live_leader_elsewhere(&ws));
    let before = team_state(&ws);
    let panes = [(CALLER, "antigravity"), (OWNER, "codex")];

    let refused = claim_leader(&hermetic, &ws, &panes, Some(CALLER), false);
    assert_eq!(refused.status.code(), Some(1));
    assert_eq!(json_output(&refused)["reason"], json!("force_confirm_required"));
    assert_eq!(team_state(&ws)["team_owner"], before["team_owner"]);
    assert_eq!(team_state(&ws)["leader_receiver"], before["leader_receiver"]);

    let taken = claim_leader(&hermetic, &ws, &panes, Some(CALLER), true);
    assert_eq!(json_output(&taken)["ok"], json!(true));
    let after = team_state(&ws);
    assert_eq!(after["leader_receiver"]["pane_id"], json!(CALLER));
    assert_eq!(after["leader_receiver"]["provider"], json!("claude"));
    assert_eq!(after["team_owner"]["pane_id"], json!(CALLER));
    assert!(after["team_owner"]["owner_epoch"].as_u64() > before["team_owner"]["owner_epoch"].as_u64());
}

// ── HF-1 (#571): re-claim after stop, and provider attribution ──────────────

/// The quick-started team has stopped (`team-agent stop` writes `shutdown` and
/// clears the receiver); the leader pane stays open. `owner`: the old owner row
/// the stop leaves behind (`None`: a stopped team with no owner row).
fn stopped_team_led_from(ws: &Path, owner: Option<&str>) -> Value {
    json!({
        "status": "shutdown",
        "tmux_socket": socket(ws),
        "team_owner": owner.map_or(Value::Null, |pane| json!({"pane_id": pane, "owner_epoch": 1,
            "provider": "claude", "leader_session_uuid": "stopped-team-owner",
            "claimed_via": "quick-start", "tmux_socket": socket(ws)})),
        "leader_receiver": Value::Null
    })
}

fn is_leader_team_key(key: &str) -> bool {
    key.strip_prefix("leader-").is_some_and(|hex| {
        hex.len() == 16 && hex.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

fn full_state(ws: &Path) -> Value {
    team_agent::direct_delivery::snapshot(ws).unwrap()
}

fn team_keys(state: &Value) -> Vec<String> {
    state["teams"].as_object().map(|teams| teams.keys().cloned().collect()).unwrap_or_default()
}

#[test]
fn hf1_571_claim_without_team_on_a_stopped_team_allocates_its_own_leader_team() {
    let hermetic = HermeticTestEnv::enter("generic-cli-reclaim");
    for (tag, owner) in [("owner-row-kept", Some(CALLER)), ("no-owner-row", None)] {
        let ws = hermetic.workspace(tag);
        seed_team(&ws, stopped_team_led_from(&ws, owner));
        reclaim_allocates_a_leader_team(&hermetic, &ws, tag);
    }
}

fn reclaim_allocates_a_leader_team(hermetic: &HermeticTestEnv, ws: &Path, tag: &str) {
    let ws = ws.to_path_buf();
    let before = full_state(&ws);

    let claim = claim_leader_team(hermetic, &ws, &[(CALLER, "antigravity")], Some(CALLER), None, false);
    let value = json_output(&claim);
    let resolved = value["resolved_team"].as_str().unwrap_or_default().to_string();
    assert!(
        claim.status.code() == Some(0)
            && value["status"] == json!("claimed")
            && value["reason"] == json!("vacant_acquired")
            && is_leader_team_key(&resolved),
        "claim L2 (#571): claim-leader without --team whose resolved team is terminal (status shutdown) must allocate a new leader team and answer status claimed, reason vacant_acquired, resolved_team leader-<16 hex> ({tag}); got exit {:?}: {value}",
        claim.status.code()
    );

    let after = full_state(&ws);
    assert_eq!(
        after["teams"][TEAM], before["teams"][TEAM],
        "claim L2 (#571): the terminal team and its records are not changed by the re-claim"
    );
    let team = &after["teams"][resolved.as_str()];
    let receiver = &team["leader_receiver"];
    assert_eq!(
        (receiver["pane_id"].clone(), receiver["status"].clone(), receiver["provider"].clone()),
        (json!(CALLER), json!("attached"), json!("claude")),
        "claim L2 (#571): the new leader team binds the caller pane as a vacant team: {team}"
    );
    assert_eq!(receiver["pane_current_command"], json!("antigravity"), "claim L2: the pane command stays honest: {team}");
    assert_eq!(team["team_owner"]["pane_id"], json!(CALLER), "claim L2 (#571): the new team's owner is the caller: {team}");
    for record in ["leader_receiver", "team_owner"] {
        assert_eq!(
            team[record]["provider_attribution"], json!("generic_external_cli"),
            "claim L2 (#571): a pane accepted as a generic external CLI writes provider_attribution generic_external_cli into the new {record}: {team}"
        );
    }
}

#[test]
fn hf1_571_generic_claim_records_generic_external_cli_attribution() {
    let hermetic = HermeticTestEnv::enter("generic-cli-attribution");
    let ws = hermetic.workspace("claim");
    seed_team(&ws, json!({}));

    let claim = claim_leader(&hermetic, &ws, &[(CALLER, "antigravity")], Some(CALLER), false);
    assert_eq!(json_output(&claim)["ok"], json!(true), "fixture: a vacant team is claimed");
    let team = team_state(&ws);
    for record in ["leader_receiver", "team_owner"] {
        assert_eq!(
            team[record]["provider_attribution"], json!("generic_external_cli"),
            "claim L2 (#571): every successful claim writes provider_attribution; a pane accepted as a generic external CLI writes generic_external_cli into {record}: {team}"
        );
    }
}

#[test]
fn hf1_571_adapted_provider_claim_records_attributed() {
    let hermetic = HermeticTestEnv::enter("generic-cli-attributed");
    let ws = hermetic.workspace("claim");
    seed_team(&ws, json!({}));

    let claim = claim_leader(&hermetic, &ws, &[(CALLER, "codex")], Some(CALLER), false);
    assert_eq!(json_output(&claim)["ok"], json!(true), "fixture: a vacant team is claimed");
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
fn hf1_571_renewal_of_a_legacy_record_without_attribution_records_generic_external_cli() {
    let hermetic = HermeticTestEnv::enter("generic-cli-legacy-renewal");
    let ws = hermetic.workspace("claim");
    // A binding written before HF-1: provider recorded, no provider_attribution.
    seed_team(&ws, json!({
        "team_owner": {"pane_id": CALLER, "owner_epoch": 1, "provider": "codex",
            "leader_session_uuid": "legacy"},
        "leader_receiver": {"status": "attached", "pane_id": CALLER, "owner_epoch": 1,
            "provider": "codex", "tmux_socket": socket(&ws), "leader_session_uuid": "legacy"}
    }));

    // A shell wrapper is not attributable by itself: the recorded provider is retained.
    let claim = claim_leader(&hermetic, &ws, &[(CALLER, "bash")], Some(CALLER), false);
    let value = json_output(&claim);
    assert_eq!(value["ok"], json!(true), "fixture: renewal from the bound pane: {value}");
    let team = team_state(&ws);
    assert_eq!(team["leader_receiver"]["provider"], json!("codex"), "claim L2: the recorded provider is retained: {team}");
    for record in ["leader_receiver", "team_owner"] {
        assert_eq!(
            team[record]["provider_attribution"], json!("generic_external_cli"),
            "claim L2 (#571): a retained record without provider_attribution is written as generic_external_cli in {record}: {team}"
        );
    }
}

#[test]
fn hf1_571_explicit_team_on_a_stopped_team_keeps_binding_that_team() {
    let hermetic = HermeticTestEnv::enter("generic-cli-explicit-stopped");
    let ws = hermetic.workspace("claim");
    seed_team(&ws, stopped_team_led_from(&ws, None));

    let claim = claim_leader_team(&hermetic, &ws, &[(CALLER, "antigravity")], Some(CALLER), Some(TEAM), false);
    let value = json_output(&claim);
    assert_eq!(value["ok"], json!(true), "claim L2: explicit --team keeps today's behaviour: {value}");
    assert_eq!(value["resolved_team"], json!(TEAM), "claim L2: explicit --team resolves to that team: {value}");
    let after = full_state(&ws);
    assert_eq!(team_keys(&after), vec![TEAM.to_string()], "claim L2: explicit --team never allocates a leader- team: {after}");
    assert_eq!(after["teams"][TEAM]["leader_receiver"]["pane_id"], json!(CALLER));
}

#[test]
fn hf1_571_claim_without_team_on_a_live_team_never_allocates() {
    let hermetic = HermeticTestEnv::enter("generic-cli-no-team-live");
    let ws = hermetic.workspace("claim");
    seed_team(&ws, json!({}));

    let claim = claim_leader_team(&hermetic, &ws, &[(CALLER, "antigravity")], Some(CALLER), None, false);
    assert_eq!(json_output(&claim)["ok"], json!(true));
    let after = full_state(&ws);
    assert_eq!(team_keys(&after), vec![TEAM.to_string()], "claim L2: only a terminal team triggers allocation: {after}");
    assert_eq!(after["teams"][TEAM]["leader_receiver"]["pane_id"], json!(CALLER));

    // The confirm rule still holds for a generic claim without --team.
    let ws = hermetic.workspace("claim-preempt");
    seed_team(&ws, live_leader_elsewhere(&ws));
    let before = full_state(&ws);
    let panes = [(CALLER, "antigravity"), (OWNER, "codex")];
    let refused = claim_leader_team(&hermetic, &ws, &panes, Some(CALLER), None, false);
    assert_eq!(refused.status.code(), Some(1));
    assert_eq!(json_output(&refused)["reason"], json!("force_confirm_required"));
    assert_eq!(full_state(&ws)["teams"], before["teams"], "claim L2: a refused claim writes nothing");
}

/// A real fixture tmux server whose single pane runs an unadapted agent CLI
/// stand-in (`antigravity` -> /bin/cat), with its working directory in `ws`.
#[cfg(unix)]
struct RealGenericPane {
    tmux: PathBuf,
    socket: PathBuf,
    pane: String,
    tmux_env: String,
}

#[cfg(unix)]
impl RealGenericPane {
    fn start(hermetic: &HermeticTestEnv, ws: &Path, tag: &str) -> Self {
        let tmux = hermetic::fixture_tmux_binary();
        let bin = hermetic.root().join("generic-bin");
        std::fs::create_dir_all(&bin).unwrap();
        let stub = bin.join("antigravity");
        if !stub.exists() {
            std::os::unix::fs::symlink("/bin/cat", &stub).unwrap();
        }
        let socket = hermetic::short_tmux_socket(tag);
        let run = |args: &[&str]| {
            Command::new(&tmux).arg("-S").arg(&socket).args(["-f", "/dev/null"]).args(args)
                .env_remove("TMUX").env_remove("TMUX_PANE").output().unwrap()
        };
        let out = run(&["new-session", "-d", "-s", "generic-leader", "-c", ws.to_str().unwrap(),
            "-P", "-F", "#{pane_id} #{pane_pid}", stub.to_str().unwrap()]);
        assert!(out.status.success(), "fixture: start the generic leader pane: {out:?}");
        hermetic.register_owned_tmux_socket(&socket);
        let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let (pane, pid) = text.split_once(' ').unwrap();
        hermetic.register_owned_pid(pid.parse().unwrap());
        let server = run(&["display-message", "-p", "#{pid}"]);
        let server_pid = String::from_utf8_lossy(&server.stdout).trim().to_string();
        let tmux_env = format!("{},{server_pid},0", socket.display());
        Self { tmux, socket, pane: pane.to_string(), tmux_env }
    }

    fn capture(&self) -> String {
        let out = Command::new(&self.tmux).arg("-S").arg(&self.socket)
            .args(["capture-pane", "-p", "-J", "-t", &self.pane]).output().unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// Run a CLI command as the program in this pane.
    fn run_in_pane(&self, hermetic: &HermeticTestEnv, ws: &Path, args: &[&str]) -> Output {
        let tmux_dir = self.tmux.parent().unwrap().display().to_string();
        let path = format!("{tmux_dir}:{}", std::env::var("PATH").unwrap_or_default());
        hermetic.run_cli_env(ws, args, &[("PATH", &path), ("TMUX", &self.tmux_env), ("TMUX_PANE", &self.pane)])
    }
}

#[cfg(unix)]
fn leader_inbox_text(ws: &Path, team: &str) -> String {
    std::fs::read_dir(ws.join(".team/inbox").join(team).join("leader"))
        .map(|entries| {
            entries.flatten().filter(|e| e.path().extension().is_some_and(|x| x == "jsonl"))
                .map(|e| std::fs::read_to_string(e.path()).unwrap_or_default()).collect::<Vec<_>>().join("\n")
        })
        .unwrap_or_default()
}

#[cfg(unix)]
#[test]
fn hf1_571_reclaimed_generic_leader_is_listed_live_and_reachable_at_its_new_address() {
    let hermetic = HermeticTestEnv::enter("generic-cli-reclaim-live");
    let ws = hermetic.workspace("reclaim");
    let leader = RealGenericPane::start(&hermetic, &ws, "hf1-reclaim");
    let socket = leader.socket.display().to_string();
    team_agent::state::persist::save_runtime_state(&ws, &json!({
        "active_team_key": TEAM,
        "tmux_socket": socket,
        "team_dir": ws.to_string_lossy(),
        "teams": {TEAM: {
            "status": "shutdown", "tmux_socket": socket, "team_dir": ws.to_string_lossy(), "agents": {},
            "team_owner": {"pane_id": leader.pane, "owner_epoch": 1, "provider": "claude",
                "leader_session_uuid": "stopped-team-owner", "claimed_via": "quick-start", "tmux_socket": socket},
            "leader_receiver": Value::Null
        }}
    })).unwrap();

    let claim = leader.run_in_pane(&hermetic, &ws, &["claim-leader", "--workspace", ws.to_str().unwrap(), "--json"]);
    let claim_text = format!("exit {:?}: {} {}", claim.status.code(),
        String::from_utf8_lossy(&claim.stdout), String::from_utf8_lossy(&claim.stderr));

    let listing = hermetic.run_cli(&ws, &["leaders", "--json", "--workspace", ws.to_str().unwrap()]);
    assert_eq!(listing.status.code(), Some(0), "leaders must exit 0: {listing:?}");
    let listing: Value = serde_json::from_slice(&listing.stdout).unwrap();
    let live: Vec<&Value> = listing["leaders"].as_array().into_iter().flatten()
        .filter(|row| row["status"] == json!("LIVE"))
        .collect();
    let new_team = live.iter().find_map(|row| row["team_key"].as_str().filter(|key| is_leader_team_key(key)));
    assert!(
        live.len() == 1 && new_team.is_some(),
        "claim L2 + leaders L2 (#571): after claim-leader without --team from a live generic CLI pane whose team stopped, `leaders --json --workspace` must list exactly one LIVE row, for a new leader-<16 hex> team; claim {claim_text}; leaders {listing}"
    );
    let new_team = new_team.unwrap().to_string();
    let row = live[0];
    let receiver = full_state(&ws)["teams"][new_team.as_str()]["leader_receiver"].clone();
    assert_eq!(row["pane_id"], json!(leader.pane), "leaders L2: the row is the leader's own pane: {row}");
    assert_eq!(row["provider"], json!("claude"), "leaders L2: provider is the delivery dialect: {row}");
    assert_eq!(
        row["provider_attribution"], json!("generic_external_cli"),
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
    assert_eq!(receipt["ok"], json!(true), "each-live-leader L2 (#571): a send to {address} succeeds: {send:?}");
    assert!(
        leader_inbox_text(&ws, &new_team).contains(token),
        "each-live-leader L2 (#571): the send is stored in the new team's leader inbox"
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while !leader.capture().contains(token) && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    assert!(leader.capture().contains(token), "claim L2 (#571): the message is typed into the leader pane: {}", leader.capture());
}

/// The caller's `$TMUX` names an absolute socket that the team state also records.
fn socket(ws: &Path) -> String {
    ws.join("leader.sock").to_string_lossy().into_owned()
}

fn live_leader_elsewhere(ws: &Path) -> Value {
    json!({
        "team_owner": {"pane_id": OWNER, "owner_epoch": 1, "provider": "codex",
            "leader_session_uuid": "owner"},
        "leader_receiver": {"status": "attached", "pane_id": OWNER, "owner_epoch": 1,
            "provider": "codex", "tmux_socket": socket(ws), "leader_session_uuid": "owner"}
    })
}

fn seed_team(ws: &Path, binding: Value) {
    let mut team = json!({
        "status": "alive",
        "tmux_socket": socket(ws),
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
            "tmux_socket": socket(ws),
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
    team_agent::direct_delivery::directory(ws, Some(TEAM)).unwrap().endpoint("leader").unwrap()
}

/// Run `claim-leader --team current` as the program in pane `caller` (`None`: outside tmux).
/// `panes` is every live pane on the caller's tmux server and what runs in it.
fn claim_leader(
    hermetic: &HermeticTestEnv,
    ws: &Path,
    panes: &[(&str, &str)],
    caller: Option<&str>,
    confirm: bool,
) -> Output {
    claim_leader_team(hermetic, ws, panes, caller, Some(TEAM), confirm)
}

/// `claim_leader` with an explicit `--team` choice (`None`: no `--team`).
fn claim_leader_team(
    hermetic: &HermeticTestEnv,
    ws: &Path,
    panes: &[(&str, &str)],
    caller: Option<&str>,
    team: Option<&str>,
    confirm: bool,
) -> Output {
    let fake_tmux = fake_tmux_dir(ws, panes, caller);
    let path = format!("{}:{}", fake_tmux.display(), std::env::var("PATH").unwrap_or_default());
    let tmux = format!("{},4242,0", socket(ws));
    let mut args = vec!["claim-leader", "--workspace", ws.to_str().unwrap(), "--json"];
    if let Some(team) = team {
        args.extend(["--team", team]);
    }
    if confirm {
        args.push("--confirm");
    }
    let mut env = vec![("PATH", path.as_str())];
    if let Some(pane) = caller {
        env.extend([("TMUX", tmux.as_str()), ("TMUX_PANE", pane)]);
    }
    hermetic.run_cli_env(ws, &args, &env)
}

/// A `tmux` that lists exactly `panes` and reports the caller's command.
/// It reports no pane PID, so attribution never reads a real process.
fn fake_tmux_dir(ws: &Path, panes: &[(&str, &str)], caller: Option<&str>) -> std::path::PathBuf {
    let bin_dir = ws.join("fake-bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    let lines = panes
        .iter()
        .map(|(pane, command)| {
            format!("{pane}\tteam-current\t0\tleader\t0\t/dev/ttys001\t{command}\t1\t{}\t1\t0", ws.display())
        })
        .collect::<Vec<_>>()
        .join("\n");
    let command = panes
        .iter()
        .find(|(pane, _)| Some(*pane) == caller)
        .map_or("", |(_, command)| command);
    let script = format!(
        "#!/bin/sh\ncase \" $* \" in\n  *\" list-panes \"*)\n    printf '%s\\n' '{lines}'\n    exit 0\n    ;;\n  *\" display-message \"*)\n    printf '{command}\\n'\n    exit 0\n    ;;\n  *)\n    exit 0\n    ;;\nesac\n"
    );
    let tmux = bin_dir.join("tmux");
    std::fs::write(&tmux, script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmux, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    bin_dir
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
