//! P0-H4-3 (rows R4 and N1, card H4#3): a team restart whose replacement for one seat fails.
//!
//! Contract (L2 `backend:continuity/a-team-restart-builds-each-replacement-before-retiring-the-live-session-and-reports-every-teammates-outcome`):
//! - A team restart builds each replacement before it retires a live session, keeps the
//!   original seats authoritative when the build fails, and reports every teammate as
//!   restarted or failed. A replacement counts as verified only while its provider process is
//!   alive at the readiness check; a replacement whose provider has exited is a failed seat
//!   (phase `readiness`) and that seat's original pane is kept (ruling N1).
//! - A failed operation leaves every live resource tracked or reclaimed. When a failed seat's
//!   original pane is still live, its row keeps that original pane's `pane_id`; `pane_id` is
//!   removed only when no live pane of the seat remains (row R4).
//!
//! Black-box: the shipped binary; the provider is a public-PATH `copilot` wrapper that runs
//! the built-in fake worker, or fails on purpose for one seat when the test drops a fault file
//! (`exit`: the provider exits at once while its pane stays; `kill-pane`: the replacement pane
//! dies at launch). Owned private tmux server and owned fixture caller.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

#[path = "e2e/framework.rs"]
pub mod framework;
#[path = "support/provider_stub.rs"]
mod provider_stub;
use framework::*;

const MODEL: &str = "gpt-5.5";

struct Fixture {
    ws: TestWorkspace,
    path: String,
    team: &'static str,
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
            "#!/usr/bin/env bash\nset -eu\ncase \"${{1:-}}\" in\n --version) echo 'copilot-test-target 1.0.0'; exit 0 ;;\n --list-models) printf '{MODEL}\\n'; exit 0 ;;\nesac\n[ -n \"${{TMUX_PANE:-}}\" ] || exit 0\nseat=$(tmux display-message -p -t \"$TMUX_PANE\" '#{{window_name}}')\nfault=\"$PWD/.h4-fault-$seat\"\nif [ -f \"$fault\" ]; then\n  mode=$(cat \"$fault\")\n  echo \"fault-injected: $mode for $seat\" >&2\n  if [ \"$mode\" = kill-pane ]; then kill -9 \"$PPID\"; fi\n  exit 1\nfi\n[ -t 1 ] && {ready}\nexec -a copilot {} fake-worker --workspace \"$PWD\" --agent-id \"$seat\"\n",
            quote(&ta_binary()),
            ready = provider_stub::copilot_ready_printf(),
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
            "[h4-3] $ {}\n[h4-3]   exit={}\n[h4-3]   stdout={}\n[h4-3]   stderr={}",
            result.argv.join(" "),
            result.exit_code,
            result.stdout.trim(),
            result.stderr.trim()
        );
        result
    }

    fn start(&self) {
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

    fn fault(&self, id: &str, mode: &str) {
        fs::write(self.ws.path().join(format!(".h4-fault-{id}")), mode).unwrap();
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

fn failed_agent<'a>(receipt: &'a Value, id: &str) -> Option<&'a Value> {
    receipt["failed_agents"]
        .as_array()?
        .iter()
        .find(|entry| entry["agent_id"] == id)
}

#[test]
fn replacement_whose_provider_exited_is_a_failed_seat_and_the_original_pane_is_kept() {
    let fx = Fixture::new("h4n1", "h4n1");
    fx.start();
    let original = fx.row("beta")["pane_id"].as_str().expect("beta has a pane after start").to_string();
    assert!(
        fx.live_team_panes().iter().any(|(pane, _)| *pane == original),
        "fixture precondition: beta's original pane {original} is live; panes={:?}",
        fx.live_team_panes()
    );
    fx.fault("beta", "exit");

    let out = fx.run(&["restart", fx.root(), "--team", fx.team, "--json"]);
    let receipt = out.json();
    let panes = fx.live_team_panes();
    let beta = fx.row("beta");

    assert!(
        !(receipt["ok"] == true && receipt["status"] == "restarted"),
        "N1 contract (a replacement counts as verified only while its provider is alive at the readiness check; \
         otherwise the seat fails in phase readiness) violated: the restart answered ok:true, status:restarted \
         although beta's provider exited at launch\nexit={}\nreceipt={receipt}",
        out.exit_code
    );
    assert_eq!(
        (out.exit_code, receipt["ok"].clone(), receipt["status"].clone()),
        (1, Value::Bool(false), Value::String("partial".into())),
        "N1 contract: one failed seat makes the restart partial (ok:false, exit 1); receipt={receipt}"
    );
    assert_eq!(
        failed_agent(&receipt, "beta").map(|entry| entry["phase"].clone()),
        Some(Value::String("readiness".into())),
        "N1 contract: beta is reported failed in phase `readiness`; receipt={receipt}"
    );
    assert_eq!(
        beta["pane_id"].as_str(),
        Some(original.as_str()),
        "N1 contract: beta's original pane is kept and stays the seat's tracked pane; beta row={beta} panes={panes:?}"
    );
    assert!(
        panes.iter().any(|(pane, _)| *pane == original),
        "N1 contract: beta's original pane {original} is still live (never retired for an unverified replacement); \
         panes={panes:?}"
    );
}

#[test]
fn partial_restart_keeps_the_failed_seats_live_original_pane_tracked() {
    let fx = Fixture::new("h4r4", "h4r4");
    fx.start();
    let original = fx.row("beta")["pane_id"].as_str().expect("beta has a pane after start").to_string();
    fx.fault("beta", "kill-pane");

    let out = fx.run(&["restart", fx.root(), "--team", fx.team, "--json"]);
    let receipt = out.json();
    let panes = fx.live_team_panes();
    let state = fx.ws.read_state();
    let tracked: Vec<String> = ["alpha", "beta"]
        .iter()
        .filter_map(|id| fx.row(id)["pane_id"].as_str().map(str::to_string))
        .collect();
    let untracked: Vec<&(String, String)> = panes.iter().filter(|(pane, _)| !tracked.contains(pane)).collect();
    let beta = fx.row("beta");

    assert!(
        untracked.is_empty(),
        "R4 contract (a failed operation leaves every live resource tracked or reclaimed; a failed seat whose \
         original pane is still live keeps that pane's pane_id) violated: live team panes no row tracks={untracked:?}\n\
         beta row={beta}\nreceipt={receipt}\nstate={state}"
    );
    if panes.iter().any(|(pane, _)| *pane == original) {
        assert_eq!(
            beta["pane_id"].as_str(),
            Some(original.as_str()),
            "R4 contract: beta's original pane {original} is still live, so beta's row keeps its pane_id; beta row={beta}"
        );
    } else {
        assert!(
            beta["pane_id"].is_null() || panes.iter().any(|(pane, _)| Some(pane.as_str()) == beta["pane_id"].as_str()),
            "R4 contract: pane_id names a live pane or is removed only when no live pane of the seat remains; \
             beta row={beta} panes={panes:?}"
        );
    }
    assert_ne!(
        receipt["status"], "restarted",
        "R4 contract: a seat whose replacement failed is reported failed, not restarted; receipt={receipt}"
    );
}
