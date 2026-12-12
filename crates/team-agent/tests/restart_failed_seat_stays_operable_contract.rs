//! P0-H4-3 step 2 (Issue #479, card H4 checkpoint #3): after a partial team restart kept a failed
//! seat's original pane, that seat stays operable by the leader's own commands.
//!
//! Contract (wiki `d5dfe43f`):
//! - L2 `backend:continuity/a-team-restart-builds-each-replacement-before-retiring-the-live-session-and-reports-every-teammates-outcome`:
//!   a failed seat whose original pane was kept stays operable. `start <agent> --session preserve`
//!   brings it back `running` in exactly one live pane with its session kept; `stop <agent>` retires
//!   that pane and records the seat stopped while its siblings keep running; a later team restart
//!   restarts it like any running seat. None of them is refused with `unknown physical identity` or
//!   `agent ownership/liveness is unverified` while the kept pane is proven to be the seat's.
//!   Nothing recovers the seat by itself: no self-healing or retry loop.
//! - L2 `backend:continuity/a-teammate-is-started-by-name-and-a-live-seat-is-never-duplicated`: the
//!   kept seat is observed through its pane like a recorded running seat, never duplicated.
//!
//! Black-box: the shipped binary; the provider is a public-PATH `copilot` wrapper that runs the
//! built-in fake worker, or exits at once for beta while the test's fault file exists (the
//! replacement's provider exits, so the restart fails beta in phase `readiness` and keeps beta's
//! original pane). The fault is removed before the recovery command. Owned private tmux server and
//! owned fixture caller.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

#[path = "e2e/framework.rs"]
pub mod framework;
use framework::*;

const MODEL: &str = "gpt-5.5";
/// The refusals the live card met on the kept seat (Issue #479).
const REFUSALS: [&str; 2] = ["unknown physical identity", "ownership/liveness is unverified"];

struct Fixture {
    ws: TestWorkspace,
    path: String,
    team: &'static str,
}

/// What the partial restart left behind for beta.
struct Kept {
    original: String,
    session: Value,
    alpha_pane: String,
}

impl Fixture {
    fn new(tag: &str, team: &'static str) -> Self {
        let ws = TestWorkspace::new(tag).with_owned_caller();
        let root = ws.path().to_path_buf();
        let team_dir = root.join(".team").join("current");
        fs::create_dir_all(team_dir.join("agents")).unwrap();
        fs::write(team_dir.join("TEAM.md"), "Coordinate the controlled team.\n").unwrap();
        for id in ["alpha", "beta"] {
            fs::write(
                team_dir.join("agents").join(format!("{id}.md")),
                format!(
                    "---\nprovider: copilot\nmodel: {MODEL}\ndangerously_skip_permissions: false\ntools: [mcp_team]\n---\nHandle the assigned message.\n"
                ),
            )
            .unwrap();
        }
        let bin = root.join("test-bin");
        fs::create_dir_all(&bin).unwrap();
        let script = format!(
            "#!/usr/bin/env bash\nset -eu\ncase \"${{1:-}}\" in\n --version) echo 'copilot-test-target 1.0.0'; exit 0 ;;\n --list-models) printf '{MODEL}\\n'; exit 0 ;;\nesac\nif [ -z \"${{TEAM_AGENT_AGENT_ID:-}}\" ] || [ -z \"${{TEAM_AGENT_WORKSPACE:-}}\" ]; then exit 0; fi\nfault=\"${{TEAM_AGENT_WORKSPACE}}/.h4k-fault-${{TEAM_AGENT_AGENT_ID}}\"\nif [ -f \"$fault\" ]; then\n  echo \"fault-injected: provider exits for ${{TEAM_AGENT_AGENT_ID}}\" >&2\n  exit 1\nfi\nexec -a copilot {} fake-worker --workspace \"${{TEAM_AGENT_WORKSPACE}}\" --agent-id \"${{TEAM_AGENT_AGENT_ID}}\"\n",
            quote(&ta_binary())
        );
        let executable = bin.join("copilot");
        fs::write(&executable, script).unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o755)).unwrap();
        let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default());
        Self { ws, path, team }
    }

    fn root(&self) -> &str {
        self.ws.path().to_str().unwrap()
    }

    fn run(&self, args: &[&str]) -> TaResult {
        let result = run_ta_env(&self.ws, args, &[("PATH", &self.path)]);
        eprintln!(
            "[h4-3k] $ {}\n[h4-3k]   exit={}\n[h4-3k]   stdout={}\n[h4-3k]   stderr={}",
            result.argv.join(" "),
            result.exit_code,
            result.stdout.trim(),
            result.stderr.trim()
        );
        result
    }

    fn row(&self, id: &str) -> Value {
        let state = self.ws.read_state();
        let row = state["teams"][self.team]["agents"][id].clone();
        if row.is_null() { state["agents"][id].clone() } else { row }
    }

    fn socket(&self) -> String {
        let state = self.ws.read_state();
        state["teams"][self.team]["tmux_socket"]
            .as_str()
            .or_else(|| state["tmux_socket"].as_str())
            .filter(|socket| !socket.is_empty())
            .expect("state records the team's tmux socket")
            .to_string()
    }

    /// Live (not dead) panes of the team's worker session: (pane_id, window_name).
    fn live_team_panes(&self) -> Vec<(String, String)> {
        let session = worker_session_name(&self.ws, self.team);
        let out = Command::new(tmux_bin())
            .args(["-S", &self.socket(), "list-panes", "-s", "-t", &format!("={session}"), "-F", "#{pane_id} #{window_name} #{pane_dead}"])
            .output()
            .expect("list team panes");
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|line| {
                let mut parts = line.split_whitespace();
                let (pane, window, dead) = (parts.next()?, parts.next()?, parts.next()?);
                (dead == "0").then(|| (pane.to_string(), window.to_string()))
            })
            .collect()
    }

    fn live_panes_of(&self, window: &str) -> Vec<String> {
        self.live_team_panes().into_iter().filter(|(_, name)| name == window).map(|(pane, _)| pane).collect()
    }

    fn status_nodes(&self) -> Vec<Value> {
        let out = self.run(&["status", "--workspace", self.root(), "--team", self.team, "--json"]);
        parsed(&out)["nodes"].as_array().cloned().unwrap_or_default()
    }

    /// The live card's situation: beta's replacement provider exits at launch, so the team restart
    /// is partial, beta is reported failed and beta's original pane is kept and still tracked
    /// (rows R4 + N1, green at 004554320). The fault is then removed.
    fn partial_restart_keeping_betas_original(&self) -> Kept {
        let team_dir = self.ws.path().join(".team").join("current");
        let started = self.run(&[
            "start", "--from", team_dir.to_str().unwrap(), "--workspace", self.root(), "--team", self.team,
            "--no-display", "--json",
        ]);
        assert!(
            quick_start_workers_available(&started),
            "fixture precondition: the team must start\nstdout={}\nstderr={}",
            started.stdout,
            started.stderr
        );
        let original = self.row("beta")["pane_id"].as_str().expect("beta has a pane after start").to_string();
        let fault = self.ws.path().join(".h4k-fault-beta");
        fs::write(&fault, "exit").unwrap();

        let out = self.run(&["restart", self.root(), "--team", self.team, "--json"]);
        let receipt = parsed(&out);
        let beta = self.row("beta");
        let panes = self.live_team_panes();
        assert!(
            out.exit_code != 0 && failed_agent(&receipt, "beta").is_some(),
            "fixture precondition: the restart reports beta failed (partial, exit 1)\nexit={}\nstdout={}\nstderr={}",
            out.exit_code,
            out.stdout,
            out.stderr
        );
        assert_eq!(
            beta["pane_id"].as_str(),
            Some(original.as_str()),
            "fixture precondition: beta's row keeps its original pane after the partial restart; beta row={beta}"
        );
        assert!(
            panes.iter().any(|(pane, _)| *pane == original),
            "fixture precondition: beta's original pane {original} is still live; panes={panes:?}"
        );
        fs::remove_file(&fault).unwrap();
        // alpha's replacement succeeded, so the restart legitimately moved alpha to a new pane: the sibling's
        // baseline is its pane after the partial restart, not after the first start.
        let alpha_pane = self.row("alpha")["pane_id"].as_str().expect("alpha has a pane after the restart").to_string();
        Kept { original, session: beta["session_id"].clone(), alpha_pane }
    }

    /// The sibling never moves while beta is recovered.
    fn assert_alpha_untouched(&self, kept: &Kept, after: &str) {
        let alpha = self.row("alpha");
        assert!(
            alpha["pane_id"].as_str() == Some(kept.alpha_pane.as_str())
                && self.live_team_panes().iter().any(|(pane, _)| *pane == kept.alpha_pane),
            "#479 contract (the sibling keeps running) violated after {after}: alpha left its live pane {}; alpha row={alpha} panes={:?}",
            kept.alpha_pane,
            self.live_team_panes()
        );
    }

    /// beta is `running` in exactly one live pane of its window, named by its row, with its session kept.
    fn assert_beta_running_once(&self, kept: &Kept, after: &str) {
        let beta = self.row("beta");
        let panes = self.live_panes_of("beta");
        assert_eq!(
            beta["status"], "running",
            "#479 contract (the kept seat comes back running) violated after {after}: beta row={beta} live beta panes={panes:?}"
        );
        assert_eq!(
            panes.len(),
            1,
            "#479 contract (a live seat is never duplicated) violated after {after}: live beta panes={panes:?} beta row={beta}"
        );
        assert_eq!(
            beta["pane_id"].as_str(),
            panes.first().map(String::as_str),
            "#479 contract: beta's row names its one live pane after {after}; beta row={beta} live beta panes={panes:?}"
        );
        if kept.session.as_str().is_some_and(|session| !session.is_empty()) {
            assert_eq!(
                beta["session_id"], kept.session,
                "#479 contract (no teammate loses its context) violated after {after}: beta's session changed; beta row={beta}"
            );
        }
    }
}

fn tmux_bin() -> PathBuf {
    std::env::var_os("CONTRACT_TMUX")
        .map(PathBuf::from)
        .filter(|path| path.is_file())
        .unwrap_or_else(|| PathBuf::from("tmux"))
}

fn quote(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"))
}

/// stdout as JSON, or null when the command printed something else (the assertion shows both streams).
fn parsed(out: &TaResult) -> Value {
    serde_json::from_str(&out.stdout).unwrap_or(Value::Null)
}

/// `failed_agents` entry for `id`, in a flat restart receipt or in any canonical step receipt.
fn failed_agent(receipt: &Value, id: &str) -> Option<Value> {
    let steps = receipt["steps"].as_array().cloned().unwrap_or_default();
    std::iter::once(receipt.clone())
        .chain(steps.into_iter().map(|step| step["receipt"].clone()))
        .filter_map(|r| r["failed_agents"].as_array().cloned())
        .flatten()
        .find(|entry| entry["agent_id"] == id)
}

fn refusal(out: &TaResult) -> Option<&'static str> {
    REFUSALS.into_iter().find(|text| out.stdout.contains(text) || out.stderr.contains(text))
}

/// The command did its work: exit 0, `ok: true`, and none of the #479 refusals.
fn assert_acted(out: &TaResult, what: &str) {
    let receipt = parsed(out);
    assert!(
        refusal(out).is_none() && out.exit_code == 0 && receipt["ok"] == true,
        "#479 contract (a failed seat whose original pane was kept stays operable by {what}; it is never refused \
         with `unknown physical identity` or `agent ownership/liveness is unverified`) violated: refusal={:?} exit={}\n\
         stdout={}\nstderr={}",
        refusal(out),
        out.exit_code,
        out.stdout.trim(),
        out.stderr.trim()
    );
}

#[test]
fn kept_seat_after_a_partial_restart_starts_again_keeping_its_session() {
    let fx = Fixture::new("h4k1", "h4k1");
    let kept = fx.partial_restart_keeping_betas_original();

    // No self-healing: one read-only status run leaves the kept seat exactly as the restart left it.
    let before = (fx.row("beta")["status"].clone(), fx.row("beta")["pane_id"].clone(), fx.live_team_panes());
    let _ = fx.status_nodes();
    let after = (fx.row("beta")["status"].clone(), fx.row("beta")["pane_id"].clone(), fx.live_team_panes());
    assert_eq!(
        before, after,
        "no self-healing: a status run must not change the failed seat or the team's panes by itself"
    );

    let out = fx.run(&["start", "beta", "--workspace", fx.root(), "--team", fx.team, "--session", "preserve", "--json"]);
    assert_acted(&out, "`start beta --session preserve`");
    fx.assert_beta_running_once(&kept, "start --session preserve");
    fx.assert_alpha_untouched(&kept, "start --session preserve");

    let nodes = fx.status_nodes();
    let node = |id: &str| nodes.iter().find(|n| n["name"] == id).cloned().unwrap_or(Value::Null);
    let (alpha, beta) = (node("alpha"), node("beta"));
    assert!(
        beta["runtime_status"] == alpha["runtime_status"]
            && beta["observation_reason"] != "stopped_registration_has_live_pane",
        "#479 contract: once started again, status projects beta like its running sibling alpha; alpha={alpha} beta={beta}"
    );
}

#[test]
fn kept_seat_after_a_partial_restart_can_be_stopped_and_started_again() {
    let fx = Fixture::new("h4k2", "h4k2");
    let kept = fx.partial_restart_keeping_betas_original();

    let stop = fx.run(&["stop", "beta", "--workspace", fx.root(), "--team", fx.team, "--json"]);
    assert_acted(&stop, "`stop beta`");
    let beta = fx.row("beta");
    let panes = fx.live_team_panes();
    assert!(
        !panes.iter().any(|(pane, window)| *pane == kept.original || window == "beta"),
        "#479 contract (`stop <agent>` retires the kept pane) violated: a live beta pane remains; kept={} panes={panes:?} \
         beta row={beta}",
        kept.original
    );
    assert_eq!(
        beta["status"], "stopped",
        "#479 contract (`stop <agent>` records the seat stopped) violated: beta row={beta}"
    );
    fx.assert_alpha_untouched(&kept, "stop beta");

    let start = fx.run(&["start", "beta", "--workspace", fx.root(), "--team", fx.team, "--session", "preserve", "--json"]);
    assert_acted(&start, "`start beta --session preserve` after `stop beta`");
    fx.assert_beta_running_once(&kept, "stop beta then start --session preserve");
    fx.assert_alpha_untouched(&kept, "stop beta then start --session preserve");
}

#[test]
fn team_restart_after_a_partial_restart_restarts_the_kept_seat() {
    let fx = Fixture::new("h4k3", "h4k3");
    let kept = fx.partial_restart_keeping_betas_original();

    let out = fx.run(&["team", "restart", "--workspace", fx.root(), "--team", fx.team, "--json"]);
    assert_acted(&out, "a later `team restart`");
    let receipt = parsed(&out);
    assert!(
        failed_agent(&receipt, "beta").is_none(),
        "#479 contract (a later team restart restarts the kept seat like any running seat) violated: beta failed again; \
         receipt={receipt}"
    );
    for id in ["alpha", "beta"] {
        let row = fx.row(id);
        let panes = fx.live_panes_of(id);
        assert!(
            row["status"] == "running" && panes.len() == 1 && row["pane_id"].as_str() == panes.first().map(String::as_str),
            "#479 contract: after the team restart {id} is running in exactly one live pane named by its row; \
             row={row} live {id} panes={panes:?}"
        );
    }
    assert!(
        !fx.live_team_panes().iter().any(|(pane, _)| *pane == kept.original),
        "#479 contract: the restart replaced beta and retired the kept original pane {} after the replacement was verified; \
         panes={:?}",
        kept.original,
        fx.live_team_panes()
    );
    if kept.session.as_str().is_some_and(|session| !session.is_empty()) {
        assert_eq!(
            fx.row("beta")["session_id"], kept.session,
            "#479 contract (no teammate loses its context): the team restart kept beta's session"
        );
    }
}
