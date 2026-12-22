//! M43: a leader whose pane cwd tmux cannot report starts a new team when it
//! names the workspace explicitly.
//!
//! After a volume is unmounted and remounted, a tmux server that outlived it
//! reports an empty `pane_current_path` for every pane, including panes opened
//! later with a valid `-c`. The pane is live and owns the calling process; only
//! its directory is unknown. An explicit `--workspace` that resolves to an
//! existing directory supplies that one missing fact. It replaces nothing else:
//! an omitted or invalid workspace, a pane that is not live, and a process the
//! pane does not own are still refused before anything is written.
//!
//! Black-box: real CLI, real tmux, fake workers, isolated HOME. A PATH `tmux`
//! wrapper blanks `#{pane_current_path}` for the caller's pane alone; every other
//! field and pane is real.
#![cfg(unix)]
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

#[path = "e2e/framework.rs"]
pub mod framework;
use framework::hermetic_guard as hermetic;

use framework::{
    run_ta_env, ta_binary, tmux_session_exists_on_socket, tmux_windows_on_socket, wait_for, TaResult, TestWorkspace,
};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;
use team_agent::messaging::leader_channel::{resolve_live_leader_channel, LeaderChannelResolution};
use team_agent::tmux_backend::{RealCommandRunner, TmuxBackend};

const FAKE: [&str; 4] = ["--provider", "fake", "--bypass", "false"];

/// One live leader pane, plus an unrelated directory its commands run from.
struct Leader {
    ws: TestWorkspace,
    elsewhere: PathBuf,
    blind_path: String,
    socket: String,
    pane: String,
}

impl Leader {
    fn new(tag: &str) -> Self {
        Self::over(TestWorkspace::new(tag).with_owned_caller())
    }

    fn over(ws: TestWorkspace) -> Self {
        let caller = ws.caller.as_ref().unwrap();
        let env = caller_env(caller);
        let socket = env_value(&env, "TMUX").split(',').next().unwrap().to_string();
        let pane = env_value(&env, "TMUX_PANE");
        let elsewhere = caller.workspace("elsewhere");
        let (tmux, blind_path) = blind_tmux(&caller.root().join("blind-bin"), &socket, &pane);

        // The wrapper must create exactly the incident's observation.
        let row = |tmux: &Path| {
            let out = Command::new(tmux)
                .args(["-S", &socket, "list-panes", "-a", "-F", "#{pane_id}|#{pane_current_path}|#{pane_pid}"])
                .output().unwrap();
            assert!(out.status.success(), "{out:?}");
            String::from_utf8(out.stdout).unwrap().trim().split('|').map(String::from).collect::<Vec<_>>()
        };
        let (seen, real) = (row(&tmux), row(&hermetic::fixture_tmux_binary()));
        assert!(!real[1].is_empty(), "fixture pane must have a real cwd: {real:?}");
        assert_eq!(seen, [real[0].clone(), String::new(), real[2].clone()], "only the cwd may be blanked");
        Self { ws, elsewhere, blind_path, socket, pane }
    }

    /// Run the CLI beneath the leader pane, from `cwd`, with an unreadable pane cwd.
    fn blind(&self, cwd: &Path, args: &[&str]) -> TaResult {
        self.blind_env(cwd, args, &[])
    }

    fn blind_env(&self, cwd: &Path, args: &[&str], extra: &[(&str, &str)]) -> TaResult {
        let mut env = vec![("PATH", self.blind_path.as_str()), ("PANE_TEST_CWD", cwd.to_str().unwrap())];
        env.extend_from_slice(extra);
        self.finish(run_ta_env(&self.ws, args, &env))
    }

    /// As `blind`, and the command itself inherits a directory that is gone.
    fn stranded(&self, args: &[&str]) -> TaResult {
        let gone = self.ws.caller.as_ref().unwrap().root().join("gone");
        let mut argv = vec!["/bin/sh", "-c", r#"mkdir "$0" && cd "$0" && rmdir "$0" && exec "$@""#, gone.to_str().unwrap()];
        let binary = ta_binary();
        argv.push(binary.to_str().unwrap());
        argv.extend_from_slice(args);
        self.blind_env(&self.elsewhere, args, &[("PANE_TEST_ARGV", &json!(argv).to_string())])
    }

    /// The same leader while tmux can still report its cwd.
    fn sighted(&self, cwd: &Path, args: &[&str]) -> TaResult {
        self.finish(run_ta_env(&self.ws, args, &[("PANE_TEST_CWD", cwd.to_str().unwrap())]))
    }

    fn finish(&self, out: TaResult) -> TaResult {
        own_worker_socket(&self.ws, self.ws.path());
        out
    }

    fn registry(&self) -> Vec<Value> {
        self.ws.caller.as_ref().unwrap().registry_entries().into_iter().map(|(_, entry)| entry).collect()
    }
}

/// A PATH whose `tmux` reports no cwd for `pane` of `socket`, and the truth otherwise.
fn blind_tmux(bin: &Path, socket: &str, pane: &str) -> (PathBuf, String) {
    fs::create_dir_all(bin).unwrap();
    let cwd = "#{pane_current_path}";
    let name = Path::new(socket).file_name().unwrap().to_str().unwrap();
    let blind = format!("#{{?#{{m:*/{name},#{{socket_path}}}},#{{?#{{==:#{{pane_id}},{pane}}},,{cwd}}},{cwd}}}");
    let tmux = bin.join("tmux");
    fs::write(&tmux, format!(
        "#!/bin/bash\nneedle='{cwd}'\nblind='{blind}'\nargs=()\nfor arg in \"$@\"; do args+=(\"${{arg//\"$needle\"/$blind}}\"); done\nexec '{}' \"${{args[@]}}\"\n",
        hermetic::fixture_tmux_binary().display(),
    )).unwrap();
    fs::set_permissions(&tmux, fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    (tmux, path)
}

fn caller_env(caller: &hermetic::HermeticTestEnv) -> Vec<(String, String)> {
    let mut command = Command::new(ta_binary());
    caller.configure_command(&mut command);
    command.get_envs()
        .filter_map(|(key, value)| Some((key.to_str()?.to_string(), value?.to_str()?.to_string())))
        .collect()
}

fn env_value(env: &[(String, String)], key: &str) -> String {
    env.iter().find(|(name, _)| name == key).unwrap_or_else(|| panic!("caller has no {key}")).1.clone()
}

fn state_path(workspace: &Path) -> PathBuf {
    workspace.join(".team/runtime/state.json")
}

fn state(workspace: &Path) -> Value {
    serde_json::from_slice(&fs::read(state_path(workspace)).unwrap()).unwrap()
}

/// Hand the server created for `workspace` to the fixture's exact cleanup ledger.
fn own_worker_socket(ws: &TestWorkspace, workspace: &Path) {
    let Ok(raw) = fs::read(state_path(workspace)) else { return };
    let state: Value = serde_json::from_slice(&raw).unwrap_or(Value::Null);
    let teams = state["teams"].as_object().into_iter().flatten().map(|(_, team)| team);
    let sockets: BTreeSet<_> = std::iter::once(&state).chain(teams)
        .filter_map(|row| row["tmux_socket"].as_str())
        .map(PathBuf::from).collect();
    for socket in sockets {
        let named = socket.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("ta-"));
        if named && socket.exists() {
            ws.register_owned_tmux_socket(&socket);
        }
    }
}

#[track_caller]
fn ok(out: &TaResult, what: &str) -> Value {
    assert!(out.is_success(), "{what}: exit={} stdout={} stderr={}", out.exit_code, out.stdout, out.stderr);
    let body = out.json();
    assert_eq!(body["ok"], true, "{what}: {body}");
    body
}

#[track_caller]
fn refused(out: &TaResult, reason: &str, what: &str) {
    assert!(!out.is_success(), "{what}: must be refused, stdout={}", out.stdout);
    let text = format!("{}{}", out.stdout, out.stderr);
    assert!(text.contains(reason), "{what}: expected {reason}, got {text}");
}

fn start<'a>(agent: &'a str, tail: &[&'a str]) -> Vec<&'a str> {
    let mut args = vec!["start", agent];
    args.extend(FAKE);
    args.extend_from_slice(tail);
    args.push("--json");
    args
}

/// Everything durable that says who leads `team` and over which workspace.
#[track_caller]
fn assert_leads(leader: &Leader, workspace: &Path, team: &str) -> Value {
    let row = state(workspace)["teams"][team].clone();
    let receiver = &row["leader_receiver"];
    assert_eq!(receiver["status"], "attached", "leader not attached: {row}");
    assert_eq!(receiver["pane_id"], leader.pane.as_str(), "receiver is another pane: {receiver}");
    assert_eq!(row["team_owner"]["pane_id"], leader.pane.as_str(), "owner is another pane: {row}");
    assert_eq!(
        receiver["authorized_team_workspace"].as_str().map(Path::new), Some(workspace),
        "the binding must be scoped to the named workspace: {receiver}"
    );
    // The verdict must survive the cwd becoming readable again: the pane then
    // reports a directory outside the workspace, and only a recorded grant
    // keeps deliveries flowing to this leader.
    let socket = receiver["tmux_socket"].as_str().unwrap();
    let transport = TmuxBackend::with_runner_for_tmux_endpoint(Box::new(RealCommandRunner), socket);
    let channel = resolve_live_leader_channel(workspace, receiver, &transport);
    assert!(
        matches!(channel, LeaderChannelResolution::Live(_)),
        "leader cannot receive once its cwd is readable: {receiver}"
    );
    assert!(
        leader.registry().iter().any(|entry| entry["team_key"] == team
            && entry["workspace"].as_str().map(Path::new) == Some(workspace)),
        "host registry misses {team}: {:?}", leader.registry()
    );
    // What an observable caller gets for the same start, free of volatile ids.
    json!({
        "mode": receiver["mode"], "provider": receiver["provider"],
        "attribution": receiver["provider_attribution"], "nonce": receiver["binding_nonce"].is_string(), "owner_provider": row["team_owner"]["provider"],
    })
}

#[track_caller]
fn assert_seat(workspace: &Path, team: &str, agent: &str) -> Value {
    let row = state(workspace)["teams"][team]["agents"][agent].clone();
    assert_eq!(row["status"], "running", "{agent}: {row}");
    assert_eq!(
        row["spawn_cwd"].as_str().map(|cwd| fs::canonicalize(cwd).unwrap()).as_deref(), Some(workspace),
        "{agent} must run in the named workspace: {row}"
    );
    row
}

fn files(root: &Path) -> BTreeSet<PathBuf> {
    fn visit(at: &Path, found: &mut BTreeSet<PathBuf>) {
        for entry in fs::read_dir(at).unwrap() {
            let path = entry.unwrap().path();
            if path.file_name().is_some_and(|name| name == ".e2e-last-command-observation.json") {
                continue; // the fixture's own receipt
            }
            if path.is_dir() && !path.is_symlink() {
                visit(&path, found);
            }
            found.insert(path);
        }
    }
    let mut found = BTreeSet::new();
    visit(root, &mut found);
    found
}

/// A refusal leaves no team, seat, binding or server behind.
#[track_caller]
fn assert_untouched(leader: &Leader, before: &BTreeSet<PathBuf>, what: &str) {
    // Empty staging directories and lock files are not runtime facts.
    let added: Vec<_> = files(leader.ws.path()).difference(before)
        .filter(|path| !path.is_dir() && path.extension().is_none_or(|ext| ext != "lock"))
        .cloned().collect();
    assert!(added.is_empty(), "{what}: refusal wrote {added:?}");
    assert!(files(&leader.elsewhere).is_empty(), "{what}: refusal wrote beside the workspace");
    assert!(leader.registry().is_empty(), "{what}: refusal registered a leader: {:?}", leader.registry());
}

// ---- required behaviour (RED on 27434a5f) ----------------------------------

#[test]
fn explicit_workspace_starts_a_new_team_when_the_caller_cwd_is_unobservable() {
    let sighted = Leader::new("m43-sighted");
    let workspace = sighted.ws.path();
    let args = ["--team", "fresh", "--workspace", workspace.to_str().unwrap()];
    ok(&sighted.sighted(&sighted.elsewhere, &start("worker-1", &args)), "observable control");
    let expected = assert_leads(&sighted, workspace, "fresh");

    let blind = Leader::new("m43-blind");
    let workspace = blind.ws.path();
    let args = ["--team", "fresh", "--workspace", workspace.to_str().unwrap()];
    ok(&blind.blind(&blind.elsewhere, &start("worker-1", &args)), "unobservable cwd, explicit workspace");
    assert_seat(workspace, "fresh", "worker-1");
    assert_eq!(assert_leads(&blind, workspace, "fresh"), expected, "an unreadable cwd must not weaken the binding");
    assert!(files(&blind.elsewhere).is_empty(), "nothing may be written where the command ran");
}

#[test]
fn explicit_workspace_starts_a_roster_when_the_caller_cwd_is_unobservable() {
    let leader = Leader::over(TestWorkspace::new("m43-roster").with_fake_spec(&["alpha", "beta"]));
    let workspace = leader.ws.path();
    let path = workspace.to_str().unwrap();
    let out = leader.blind(&leader.elsewhere, &["start", "--from", path, "--workspace", path, "--team", "roster", "--json"]);
    ok(&out, "roster start");
    assert_seat(workspace, "roster", "alpha");
    assert_seat(workspace, "roster", "beta");
    assert_leads(&leader, workspace, "roster");
}

#[test]
fn relative_and_symlinked_workspaces_bind_the_canonical_directory() {
    for (tag, link) in [("m43-relative", false), ("m43-symlink", true)] {
        let leader = Leader::new(tag);
        let workspace = leader.ws.path();
        let alias = leader.ws.caller.as_ref().unwrap().root().join("alias");
        std::os::unix::fs::symlink(workspace, &alias).unwrap();
        let named = if link { alias.to_str().unwrap() } else { "." };
        let out = leader.blind(workspace, &start("worker-1", &["--team", "fresh", "--workspace", named]));
        ok(&out, tag);
        assert_seat(workspace, "fresh", "worker-1");
        assert_leads(&leader, workspace, "fresh");
    }
}

/// The reported asymmetry: one pane, one unreadable cwd. Joining a team it
/// already leads worked while creating the next team was refused.
#[test]
fn creating_a_team_and_joining_one_agree_when_the_caller_cwd_is_unobservable() {
    let leader = Leader::new("m43-agree");
    let first = leader.ws.path();
    let args = ["--team", "first", "--workspace", first.to_str().unwrap()];
    ok(&leader.sighted(first, &start("worker-1", &args)), "team bound while the cwd was readable");
    let bound = assert_leads(&leader, first, "first");
    ok(&leader.blind(first, &start("worker-2", &args)), "join the bound team");

    let next = leader.ws.caller.as_ref().unwrap().workspace("next");
    let args = ["--team", "next", "--workspace", next.to_str().unwrap()];
    let out = leader.blind(first, &start("worker-1", &args));
    own_worker_socket(&leader.ws, &next);
    ok(&out, "create the next team");
    ok(&leader.blind(first, &start("worker-2", &args)), "join the new team");
    for agent in ["worker-1", "worker-2"] {
        assert_seat(&next, "next", agent);
    }
    assert_eq!(assert_leads(&leader, &next, "next"), bound);
    assert_eq!(assert_leads(&leader, first, "first"), bound, "the first team keeps its leader");
    assert!(state(first)["teams"].get("next").is_none(), "teams stay in their own workspace");
}

/// The command inherits the lost directory too. An absolute workspace is enough
/// to create the team and then to operate it.
#[test]
fn an_absolute_workspace_operates_a_team_when_the_command_directory_is_gone() {
    let leader = Leader::new("m43-stranded");
    let workspace = leader.ws.path();
    let scope = ["--team", "fresh", "--workspace", workspace.to_str().unwrap()];
    let run = |verb: &[&str]| leader.stranded(&[verb, &scope, &["--json"]].concat());

    // Nothing may be guessed from a directory that no longer exists.
    let before = files(workspace);
    for (what, tail) in [("omitted", &["--team", "fresh"][..]), ("relative", &["--team", "fresh", "--workspace", "."])] {
        refused(&leader.stranded(&start("worker-1", tail)), "caller_cwd_unobservable", what);
        assert_untouched(&leader, &before, what);
    }

    ok(&leader.stranded(&start("worker-1", &scope)), "start the team");
    ok(&leader.stranded(&start("worker-2", &scope)), "add a worker");
    assert_seat(workspace, "fresh", "worker-1");
    assert_seat(workspace, "fresh", "worker-2");
    assert_leads(&leader, workspace, "fresh");

    ok(&run(&["send", "worker-1", "M43-STRANDED"]), "send");
    let team = state(workspace)["teams"]["fresh"].clone();
    let (socket, session) = (team["tmux_socket"].as_str().unwrap(), team["session_name"].as_str().unwrap());
    let screen = || {
        let out = Command::new(hermetic::fixture_tmux_binary())
            .args(["-S", socket, "capture-pane", "-p", "-J", "-S", "-200", "-t", &format!("{session}:worker-1")])
            .output().unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    assert!(
        wait_for(|| screen().contains("M43-STRANDED"), Duration::from_secs(15), Duration::from_millis(100)),
        "the message never reached worker-1: {}", screen()
    );

    let doctor = ok(&run(&["doctor"]), "doctor");
    assert_eq!(doctor["workspace"].as_str().map(Path::new), Some(workspace), "{doctor}");
    ok(&run(&["stop", "worker-2"]), "stop one worker");
    assert!(tmux_windows_on_socket(socket, session).iter().any(|window| window == "worker-1"), "worker-1 must survive");
    ok(&run(&["stop"]), "stop the team");
    assert!(!tmux_session_exists_on_socket(socket, session), "team session survived stop");
}

// ---- controls (GREEN before and after) -------------------------------------

#[test]
fn adding_a_worker_to_a_bound_team_ignores_an_unobservable_caller_cwd() {
    let leader = Leader::new("m43-join");
    let workspace = leader.ws.path();
    let args = ["--team", "bound", "--workspace", workspace.to_str().unwrap()];
    ok(&leader.sighted(&leader.elsewhere, &start("worker-1", &args)), "bind");
    let before = assert_leads(&leader, workspace, "bound");
    ok(&leader.blind(&leader.elsewhere, &start("worker-2", &args)), "join");
    assert_seat(workspace, "bound", "worker-2");
    assert_eq!(assert_leads(&leader, workspace, "bound"), before);
}

#[test]
fn an_omitted_workspace_is_still_refused_when_the_caller_cwd_is_unobservable() {
    let leader = Leader::new("m43-omitted");
    let workspace = leader.ws.path();
    let before = files(workspace);
    let out = leader.blind(workspace, &start("worker-1", &["--team", "fresh"]));
    refused(&out, "caller_cwd_unobservable", "seat start without --workspace");
    assert_untouched(&leader, &before, "seat start without --workspace");

    // A workspace inferred from --from was not named by the user either.
    let leader = Leader::over(TestWorkspace::new("m43-inferred").with_fake_spec(&["alpha"]));
    let workspace = leader.ws.path();
    let before = files(workspace);
    let out = leader.blind(workspace, &["start", "--from", workspace.to_str().unwrap(), "--team", "fresh", "--json"]);
    refused(&out, "caller_cwd_unobservable", "roster start without --workspace");
    assert_untouched(&leader, &before, "roster start without --workspace");
}

#[test]
fn invalid_or_ambiguous_workspaces_are_refused_when_the_caller_cwd_is_unobservable() {
    let leader = Leader::new("m43-invalid");
    let root = leader.ws.path();
    fs::write(root.join("file"), "not a directory").unwrap();
    std::os::unix::fs::symlink(root.join("gone"), root.join("dangling")).unwrap();
    fs::create_dir(root.join("other")).unwrap();
    let before = files(root);
    let at = |name: &str| root.join(name).to_str().unwrap().to_string();
    let (missing, file, dangling, other) = (at("missing"), at("file"), at("dangling"), at("other"));
    let here = root.to_str().unwrap();
    for (what, tail) in [
        ("nonexistent", vec!["--workspace", missing.as_str()]),
        ("regular file", vec!["--workspace", file.as_str()]),
        ("dangling symlink", vec!["--workspace", dangling.as_str()]),
        ("empty", vec!["--workspace", ""]),
        ("two workspaces", vec!["--workspace", here, "--workspace", other.as_str()]),
    ] {
        let mut args = vec!["--team", "fresh"];
        args.extend(tail);
        let out = leader.blind(&leader.elsewhere, &start("worker-1", &args));
        assert!(!out.is_success(), "{what}: {}", out.stdout);
        assert_untouched(&leader, &before, what);
    }
}

#[test]
fn an_explicit_workspace_does_not_vouch_for_a_dead_or_missing_pane() {
    let leader = Leader::new("m43-dead");
    let workspace = leader.ws.path();
    let args = start("worker-1", &["--team", "fresh", "--workspace", workspace.to_str().unwrap()]);
    let before = files(workspace);
    for (what, pane) in [("dead pane", "%4242"), ("no pane", "")] {
        let out = leader.blind_env(&leader.elsewhere, &args, &[("TMUX_PANE", pane)]);
        assert!(!out.is_success(), "{what}: {}", out.stdout);
        assert_untouched(&leader, &before, what);
    }
}

/// A process outside the pane copies the leader's coordinates and names a
/// valid workspace. The unreadable cwd must not turn that into authority.
#[test]
fn an_explicit_workspace_does_not_vouch_for_a_process_the_pane_does_not_own() {
    let leader = Leader::new("m43-spoof");
    let workspace = leader.ws.path();
    let before = files(workspace);
    let mut command = Command::new(ta_binary());
    command
        .args(start("worker-1", &["--team", "fresh", "--workspace", workspace.to_str().unwrap()]))
        .current_dir(&leader.elsewhere)
        .stdin(Stdio::null());
    for key in hermetic::CALLER_IDENTITY_ENVS {
        command.env_remove(key);
    }
    for (key, value) in caller_env(leader.ws.caller.as_ref().unwrap()) {
        if key != "PANE_TEST_ARGV" {
            command.env(key, value);
        }
    }
    let path = hermetic::path_with_test_binary(Some(leader.blind_path.clone().into()));
    let out = command.env("PATH", path).output().unwrap();
    assert!(!out.status.success(), "spoofed caller was admitted: {out:?}");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("invalid_caller_tuple"), "spoofed caller: {text}");
    assert_untouched(&leader, &before, "spoofed caller");
}

/// Another live leader, equally blind, names a workspace whose team is taken.
#[test]
fn an_explicit_workspace_does_not_take_over_a_team_another_leader_owns() {
    let owner = Leader::new("m43-owner");
    let workspace = owner.ws.path();
    let args = ["--team", "owned", "--workspace", workspace.to_str().unwrap()];
    ok(&owner.sighted(workspace, &start("worker-1", &args)), "owner binds");
    let before = state(workspace)["teams"]["owned"].clone();

    let intruder = Leader::new("m43-intruder");
    assert_ne!(intruder.socket, owner.socket);
    let out = intruder.blind(&intruder.elsewhere, &start("worker-2", &args));
    assert!(!out.is_success(), "intruder joined another leader's team: {}", out.stdout);
    let after = state(workspace)["teams"]["owned"].clone();
    for field in ["team_owner", "leader_receiver"] {
        assert_eq!(after[field], before[field], "{field} changed hands");
    }
    assert!(after["agents"].get("worker-2").is_none(), "intruder added a seat: {after}");
    assert!(intruder.registry().is_empty(), "{:?}", intruder.registry());
}

/// A process inside one team's worker session names a different workspace.
/// With its cwd unreadable, the explicit path must not lift it out of its own.
#[test]
fn an_explicit_workspace_does_not_let_a_worker_process_leave_its_own_workspace() {
    let leader = Leader::new("m43-worker");
    let home = leader.ws.path();
    let args = ["--team", "home", "--workspace", home.to_str().unwrap()];
    ok(&leader.sighted(home, &start("worker-1", &args)), "worker's own team");
    let team = state(home)["teams"]["home"].clone();
    let (socket, session) = (team["tmux_socket"].as_str().unwrap(), team["session_name"].as_str().unwrap());

    // A real process of the worker's session, not copied coordinates.
    let channel = leader.ws.tmux_root.path().join("worker.sock");
    let mut window = Command::new(hermetic::fixture_tmux_binary());
    window.args(["-S", socket, "new-window", "-d", "-t", &format!("{session}:"), "-c", home.to_str().unwrap()]);
    let binary = ta_binary();
    let pane = hermetic::HermeticTestEnv::start_driver(&mut window, &channel, binary.to_str().unwrap());

    let caller = leader.ws.caller.as_ref().unwrap();
    let (_, blind_path) = blind_tmux(&caller.root().join("worker-bin"), socket, &pane);
    let sighted_path = std::env::var("PATH").unwrap();
    let run = |path: &str, target: &Path| {
        let mut command = hermetic::HermeticTestEnv::driver_client(&channel, &start("inner", &["--team", "away"]), target);
        let out = command
            .env("PATH", hermetic::path_with_test_binary(Some(path.into())))
            .env("HOME", caller.home())
            .env("TMUX_TMPDIR", leader.ws.tmux_root.path())
            .env("TMUX", format!("{socket},0,0"))
            .env("TMUX_PANE", &pane)
            .output().unwrap();
        own_worker_socket(&leader.ws, target);
        out
    };

    // Control: this same process may open its own sub-team while its cwd is
    // readable, so only the unreadable cwd explains the refusal below.
    let open = caller.workspace("open");
    let out = run(&sighted_path, &open);
    assert!(out.status.success(), "readable control: {out:?}");
    assert_seat(&open, "away", "inner");

    let fenced = caller.workspace("fenced");
    let before = state(home);
    let out = run(&blind_path, &fenced);
    assert!(!out.status.success(), "a worker process left its workspace: {out:?}");
    let reply: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|error| panic!("{error}: {out:?}"));
    assert!(reply["blockers"].to_string().contains("reason="), "must be an identity refusal: {reply}");
    let written: Vec<_> = files(&fenced).into_iter()
        .filter(|path| !path.is_dir() && path.extension().is_none_or(|ext| ext != "lock")).collect();
    assert!(written.is_empty(), "refusal wrote {written:?}");
    assert!(
        leader.registry().iter().all(|entry| entry["workspace"].as_str().map(Path::new) != Some(fenced.as_path())),
        "refusal registered a leader: {:?}", leader.registry()
    );
    assert_eq!(state(home), before, "the worker's own team changed");
}
