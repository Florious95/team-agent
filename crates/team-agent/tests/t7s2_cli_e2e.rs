//! T7 Slice 2 — high-impact real-CLI E2E for the physical split and the legacy
//! excision (`.team/artifacts/t7-slice2/DEV-PLAN.md` §7.4, E1–E7).
//!
//! Every scenario drives the real `team-agent` binary in a hermetic sandbox:
//! a private HOME, a private tmux root with a ledger-owned fake Leader pane
//! (`HermeticTestEnv::for_subprocess_with_leader`) and fake provider workers.
//! Scenario assertions are structural invariants. They hold for both binaries:
//! the candidate under test, and the baseline when one is supplied.
//!
//! **Differential mode.** When `T7S2_BASELINE_BIN` names a `91e53a1d4` build, each
//! scenario runs once per binary, in separate fresh sandboxes, and every step is
//! compared after normalisation:
//! - sandbox/tmux/binary paths become tokens;
//! - hex ids become `<hex>`;
//! - digit runs become `#`;
//! - a few listed volatile fields are masked.
//!
//! Exit codes must be equal, and stdout/stderr must be equal after
//! normalisation (or equal in JSON key shape, for host-dependent steps). A set
//! variable that does not name a file fails loudly. Without the variable only
//! the invariants run, which is the mode CI uses.
//!
//! Every scenario ends with a residual check: no team-agent process may still
//! reference the sandbox workspace. The hermetic fixture then tears down its
//! exact-owned tmux root, caller pane and directories. Scenarios share no
//! sandbox, tmux root or HOME, so they need no in-binary serialization; CI runs
//! this binary in the nextest exclusive tier (t7-slice2 CONFIG-SPEC §1).
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "support/hermetic.rs"]
mod hermetic;

use hermetic::HermeticTestEnv;
use regex::Regex;
use serde_json::Value;
use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

// ───────────────────────────── sandbox & runner ─────────────────────────────

struct Sandbox {
    env: HermeticTestEnv,
    ws: PathBuf,
}

#[derive(Clone, Debug)]
struct Run {
    argv: Vec<String>,
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

impl Run {
    fn json(&self) -> Value {
        serde_json::from_str(&self.stdout).unwrap_or(Value::Null)
    }
    fn context(&self) -> String {
        format!(
            "argv={:?} code={:?}\nstdout={}\nstderr={}",
            self.argv,
            self.code,
            truncate(&self.stdout, 1600),
            truncate(&self.stderr, 800)
        )
    }
}

/// How a step is compared in differential mode.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Compare {
    /// Normalised stdout and stderr must be byte-equal.
    Exact,
    /// Host-dependent payload (e.g. host process table): JSON key shape only.
    Shape,
}

struct Step {
    run: Run,
    compare: Compare,
}

impl Sandbox {
    fn new(tag: &str) -> Self {
        let env = HermeticTestEnv::for_subprocess_with_leader("t7s2");
        let ws = env.workspace(tag);
        Self { env, ws }
    }

    fn ws(&self) -> String {
        self.ws.to_string_lossy().into_owned()
    }

    fn run(&self, bin: &Path, args: &[&str]) -> Run {
        let mut command = Command::new(bin);
        command.args(args).current_dir(&self.ws);
        self.env.configure_command(&mut command);
        hermetic::remove_actions_job_env(&mut command);
        let mut child = command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap_or_else(|e| panic!("spawn {} {args:?}: {e}", bin.display()));
        let mut out = child.stdout.take().unwrap();
        let mut err = child.stderr.take().unwrap();
        let reader_out = std::thread::spawn(move || {
            let mut text = String::new();
            let _ = out.read_to_string(&mut text);
            text
        });
        let reader_err = std::thread::spawn(move || {
            let mut text = String::new();
            let _ = err.read_to_string(&mut text);
            text
        });
        let started = Instant::now();
        let status = loop {
            if let Some(status) = child.try_wait().expect("poll CLI") {
                break status;
            }
            if started.elapsed() > Duration::from_secs(60) {
                let _ = child.kill();
                let _ = child.wait();
                panic!("CLI exceeded 60s: {args:?}");
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        Run {
            argv: args.iter().map(|s| (*s).to_string()).collect(),
            code: status.code(),
            stdout: reader_out.join().unwrap(),
            stderr: reader_err.join().unwrap(),
        }
    }

    fn write(&self, rel: &str, content: &str) {
        let path = self.ws.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    /// A fake-provider team directory `dir` (TEAM.md `name: team`) with the given agents.
    fn team(&self, dir: &str, team: &str, agents: &[&str]) {
        self.write(
            &format!("{dir}/TEAM.md"),
            &format!("---\nname: {team}\nobjective: T7 Slice 2 E2E fixture.\nprovider: fake\n---\n\nTeam.\n"),
        );
        for agent in agents {
            self.write(
                &format!("{dir}/agents/{agent}.md"),
                &format!(
                    "---\nname: {agent}\nrole: T7 Slice 2 fake worker\nprovider: fake\nmodel: fake\nauth_mode: subscription\ndangerously_skip_permissions: false\ntools:\n  - mcp_team\n---\n\nReply to the leader.\n"
                ),
            );
        }
    }

    /// team-agent processes (workers, helpers) that still reference this workspace.
    fn residual_processes(&self) -> Vec<String> {
        let needle = self.ws();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let output = Command::new("ps").args(["-axo", "pid=,command="]).output().expect("ps");
            let hits: Vec<String> = String::from_utf8_lossy(&output.stdout)
                .lines()
                .filter(|line| line.contains(needle.as_str()))
                .filter(|line| line.contains("team-agent") && !line.contains("ta43-caller"))
                .map(str::to_string)
                .collect();
            if hits.is_empty() || Instant::now() > deadline {
                return hits;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn tree(&self, root: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
        fn visit(root: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, Option<Vec<u8>>>) {
            let Ok(entries) = std::fs::read_dir(dir) else { return };
            for entry in entries.flatten() {
                let path = entry.path();
                let rel = path.strip_prefix(root).unwrap().to_path_buf();
                if path.is_dir() {
                    out.insert(rel, None);
                    visit(root, &path, out);
                } else {
                    out.insert(rel, Some(std::fs::read(&path).unwrap_or_default()));
                }
            }
        }
        let mut out = BTreeMap::new();
        visit(root, root, &mut out);
        out
    }
}

fn truncate(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…[+{} bytes]", &text[..end], text.len() - end)
}

fn exact(run: Run) -> Step {
    Step { run, compare: Compare::Exact }
}

fn shape(run: Run) -> Step {
    Step { run, compare: Compare::Shape }
}

// ───────────────────────────── differential driver ─────────────────────────────

fn candidate_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_team-agent"))
}

fn baseline_bin() -> Option<PathBuf> {
    let raw = std::env::var_os("T7S2_BASELINE_BIN")?;
    let path = PathBuf::from(raw);
    assert!(
        path.is_file(),
        "T7S2_BASELINE_BIN={} does not name a file; build 91e53a1d4 or unset it",
        path.display()
    );
    Some(path)
}

/// JSON fields whose value is legitimately time/host dependent between two
/// otherwise identical runs; masked in Exact comparison.
const VOLATILE_KEYS: &[&str] = &["activity", "health"];

fn mask_volatile(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for (key, child) in map.iter_mut() {
                if VOLATILE_KEYS.contains(&key.as_str()) {
                    *child = Value::String("<volatile>".into());
                } else {
                    mask_volatile(child);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(mask_volatile),
        _ => {}
    }
}

fn shape_of(value: &Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(map.iter().map(|(k, v)| (k.clone(), shape_of(v))).collect()),
        Value::Array(items) => Value::Array(items.first().map(shape_of).into_iter().collect()),
        Value::String(_) => Value::String("string".into()),
        Value::Number(_) => Value::String("number".into()),
        Value::Bool(b) => Value::Bool(*b),
        Value::Null => Value::Null,
    }
}

struct Normalizer {
    replacements: Vec<(String, &'static str)>,
    tmux_root: Regex,
    hex: Regex,
    digits: Regex,
}

impl Normalizer {
    fn new(sandbox: &Sandbox, bin: &Path) -> Self {
        let mut replacements = Vec::new();
        let mut push = |raw: String, token: &'static str| {
            if raw.len() > 1 {
                replacements.push((raw.replace('\'', "'\\''"), token));
                replacements.push((raw.replace('"', "\\\""), token));
                replacements.push((raw, token));
            }
        };
        push(bin.to_string_lossy().into_owned(), "{BIN}");
        push(sandbox.ws(), "{WS}");
        push(sandbox.env.home().to_string_lossy().into_owned(), "{HOME}");
        push(sandbox.env.root().to_string_lossy().into_owned(), "{ROOT}");
        // Longest first, so a path is never half-replaced by a prefix token.
        replacements.sort_by(|a, b| b.0.len().cmp(&a.0.len()));
        Self {
            replacements,
            tmux_root: Regex::new(r"(/private)?/tmp/tat-[0-9]+-[0-9]+").unwrap(),
            hex: Regex::new(r"[0-9a-f]{8,}").unwrap(),
            digits: Regex::new(r"[0-9]+").unwrap(),
        }
    }

    fn text(&self, raw: &str) -> String {
        let mut text = raw.to_string();
        for (from, token) in &self.replacements {
            text = text.replace(from.as_str(), token);
        }
        let text = self.tmux_root.replace_all(&text, "{TMUX}");
        let text = self.hex.replace_all(&text, "<hex>");
        self.digits.replace_all(&text, "#").into_owned()
    }

    /// JSON streams are parsed first and normalised value by value (strings,
    /// object keys, numbers); anything else is normalised as text.
    fn stream(&self, raw: &str, compare: Compare) -> String {
        match serde_json::from_str::<Value>(raw) {
            Ok(mut value) => {
                self.value(&mut value);
                mask_volatile(&mut value);
                if compare == Compare::Shape {
                    value = shape_of(&value);
                }
                serde_json::to_string_pretty(&value).unwrap()
            }
            Err(_) if compare == Compare::Shape => self
                .text(raw)
                .lines()
                .map(|line| line.split_whitespace().next().unwrap_or(""))
                .collect::<Vec<_>>()
                .join("\n"),
            Err(_) => self.text(raw),
        }
    }

    fn value(&self, value: &mut Value) {
        match value {
            Value::String(text) => *text = self.text(text),
            Value::Number(_) => *value = Value::String("#".into()),
            Value::Array(items) => items.iter_mut().for_each(|item| self.value(item)),
            Value::Object(map) => {
                let entries = std::mem::take(map);
                for (key, mut child) in entries {
                    self.value(&mut child);
                    map.insert(self.text(&key), child);
                }
            }
            _ => {}
        }
    }
}

type Scenario = fn(&Sandbox, &Path) -> Vec<Step>;

fn differential(tag: &str, scenario: Scenario) {
    let candidate = candidate_bin();
    let (cand_steps, cand_norm) = run_scenario(tag, scenario, &candidate);
    let Some(baseline) = baseline_bin() else { return };
    let (base_steps, base_norm) = run_scenario(tag, scenario, &baseline);
    assert_eq!(
        cand_steps.len(),
        base_steps.len(),
        "{tag}: candidate ran {} steps, baseline {}",
        cand_steps.len(),
        base_steps.len()
    );
    let mut diffs = Vec::new();
    for (index, ((cand, base), (cn, bn))) in
        cand_steps.iter().zip(&base_steps).zip(cand_norm.iter().zip(&base_norm)).enumerate()
    {
        if cand.run.code != base.run.code || cn != bn {
            let first = cn
                .0
                .lines()
                .zip(bn.0.lines())
                .find(|(a, b)| a != b)
                .map(|(a, b)| format!("first differing stdout line:\n  candidate: {a}\n  baseline:  {b}"))
                .unwrap_or_default();
            diffs.push(format!(
                "step {index} {:?}: code candidate={:?} baseline={:?}\n{first}\n--- candidate stdout ---\n{}\n--- baseline stdout ---\n{}\n--- candidate stderr ---\n{}\n--- baseline stderr ---\n{}",
                cand.run.argv,
                cand.run.code,
                base.run.code,
                truncate(&cn.0, 1500),
                truncate(&bn.0, 1500),
                truncate(&cn.1, 600),
                truncate(&bn.1, 600)
            ));
        }
    }
    assert!(
        diffs.is_empty(),
        "{tag}: candidate diverges from baseline {} in {} step(s):\n{}",
        baseline.display(),
        diffs.len(),
        diffs.join("\n\n")
    );
}

fn run_scenario(tag: &str, scenario: Scenario, bin: &Path) -> (Vec<Step>, Vec<(String, String)>) {
    let sandbox = Sandbox::new(tag);
    let steps = scenario(&sandbox, bin);
    let residual = sandbox.residual_processes();
    assert!(
        residual.is_empty(),
        "{tag} [{}]: team-agent processes still reference the workspace after the scenario: {residual:#?}",
        bin.display()
    );
    let normalizer = Normalizer::new(&sandbox, bin);
    let normalized = steps
        .iter()
        .map(|step| {
            (
                normalizer.stream(&step.run.stdout, step.compare),
                normalizer.stream(&step.run.stderr, step.compare),
            )
        })
        .collect();
    (steps, normalized)
}

// ───────────────────────────── invariant helpers ─────────────────────────────

#[track_caller]
fn assert_ok(run: &Run) {
    assert!(
        run.code == Some(0) && run.json()["ok"] == Value::Bool(true),
        "expected exit 0 and ok:true\n{}",
        run.context()
    );
}

#[track_caller]
fn assert_refused(run: &Run) {
    assert!(
        run.code != Some(0) && run.json()["ok"] == Value::Bool(false),
        "expected a non-zero exit with ok:false\n{}",
        run.context()
    );
}

fn node_status(status: &Run, name: &str) -> Option<String> {
    status.json()["nodes"]
        .as_array()?
        .iter()
        .find(|node| node["name"] == Value::String(name.into()))
        .and_then(|node| node["runtime_status"].as_str())
        .map(str::to_string)
}

const LEGACY_DOCTOR_KEYS: &[&str] = &["secret_scan", "profile_smoke", "providers", "tmux", "mcp"];

#[track_caller]
fn assert_live_default_doctor(run: &Run) {
    let value: Value = serde_json::from_str(run.stdout.trim())
        .unwrap_or_else(|e| panic!("default doctor --json must be JSON ({e})\n{}", run.context()));
    assert_eq!(
        value["schema"],
        Value::String("team-agent.doctor.v1".into()),
        "default doctor must be doctor_probe (DEV-PLAN §3.1)\n{}",
        run.context()
    );
    for key in LEGACY_DOCTOR_KEYS {
        assert!(
            value.get(*key).is_none(),
            "default doctor emitted legacy-chain key `{key}` — the unreachable branch ran\n{}",
            run.context()
        );
    }
}

// ───────────────────────────── E1 · lifecycle ─────────────────────────────

fn e1_lifecycle(sb: &Sandbox, bin: &Path) -> Vec<Step> {
    sb.team("team", "demo", &["worker"]);
    let ws = sb.ws();
    let start = sb.run(bin, &["start", "--from", "./team", "--workspace", &ws, "--team", "demo", "--json"]);
    assert_ok(&start);
    let status = sb.run(bin, &["status", "--json"]);
    assert_eq!(node_status(&status, "worker").as_deref(), Some("running"), "{}", status.context());
    let doctor = sb.run(bin, &["doctor", "--json"]);
    assert_live_default_doctor(&doctor);
    let send = sb.run(bin, &["send", "worker", "hello from t7s2", "--json"]);
    assert_ok(&send);
    let restart = sb.run(bin, &["restart", "--allow-fresh", "--team", "demo", "--json"]);
    assert_ok(&restart);
    let shutdown = sb.run(bin, &["shutdown", "--json"]);
    assert_ok(&shutdown);
    assert_eq!(shutdown.json()["status"], Value::String("ok".into()), "{}", shutdown.context());
    let after = sb.run(bin, &["status", "--json"]);
    assert_eq!(node_status(&after, "worker").as_deref(), Some("stopped"), "{}", after.context());
    // `doctor` scans live state; after shutdown its scope link is host-independent.
    vec![exact(start), exact(status), shape(doctor), exact(send), exact(restart), exact(shutdown), exact(after)]
}

#[test]
fn e1_lifecycle_start_status_send_restart_shutdown() {
    differential("e1", e1_lifecycle);
}

// ───────────────────────────── E2 · doctor ─────────────────────────────

fn e2_doctor(sb: &Sandbox, bin: &Path) -> Vec<Step> {
    let default_json = sb.run(bin, &["doctor", "--json"]);
    assert_live_default_doctor(&default_json);
    let spec = sb.run(bin, &["doctor", "./no-such-spec", "--json"]);
    assert_live_default_doctor(&spec);
    let human = sb.run(bin, &["doctor"]);
    assert_ne!(human.code, Some(0), "fresh workspace doctor is not healthy\n{}", human.context());
    let fix = sb.run(bin, &["doctor", "--fix", "--json"]);
    assert_refused(&fix);
    assert_eq!(fix.json()["error"], Value::String("--fix requires --gate".into()), "{}", fix.context());
    let bogus = sb.run(bin, &["doctor", "--gate", "bogus", "--json"]);
    assert_refused(&bogus);
    let schema = sb.run(bin, &["doctor", "--fix-schema", "--json"]);
    assert_ok(&schema);
    let refused = sb.run(bin, &["doctor", "--gate", "orphans", "--fix", "--json"]);
    assert_refused(&refused);
    let cleanup = sb.run(bin, &["doctor", "--cleanup-orphans", "--json"]);
    assert_eq!(cleanup.json()["dry_run"], Value::Bool(true), "{}", cleanup.context());
    let comms = sb.run(bin, &["doctor", "--comms", "--json"]);
    assert!(comms.json()["boundary"].is_string(), "{}", comms.context());
    vec![
        shape(default_json),
        shape(spec),
        shape(human),
        exact(fix),
        exact(bogus),
        exact(schema),
        exact(refused),
        shape(cleanup),
        exact(comms),
    ]
}

#[test]
fn e2_doctor_default_is_doctor_probe_and_flag_branches_hold() {
    differential("e2", e2_doctor);
}

// ───────────────────────────── E3 · retired / unknown ─────────────────────────────

fn e3_retired(sb: &Sandbox, bin: &Path) -> Vec<Step> {
    let ws_before = sb.tree(&sb.ws);
    let home_before = sb.tree(sb.env.home());
    let mut steps = Vec::new();
    for verb in ["quick-start", "coordinator", "attach-leader", "takeover"] {
        for tail in [&[][..], &["--help"], &["--json"], &["--workspace", "./missing"], &["--json", "--team", "x"]] {
            let mut argv = vec![verb];
            argv.extend_from_slice(tail);
            let run = sb.run(bin, &argv);
            assert!(
                run.code != Some(0) && format!("{}{}", run.stdout, run.stderr).contains("retired"),
                "retired verb must refuse and say so\n{}",
                run.context()
            );
            steps.push(exact(run));
        }
    }
    for unknown in ["statu", "", "zzzzzzzz"] {
        let run = sb.run(bin, &[unknown]);
        assert_eq!(run.code, Some(1), "unknown command exits 1\n{}", run.context());
        steps.push(exact(run));
    }
    assert_eq!(sb.tree(&sb.ws), ws_before, "retired/unknown verbs must not touch the workspace");
    assert_eq!(sb.tree(sb.env.home()), home_before, "retired/unknown verbs must not touch HOME");
    steps
}

#[test]
fn e3_retired_and_unknown_verbs_fail_closed_without_side_effects() {
    differential("e3", e3_retired);
}

// ───────────────────────────── E4 · sibling teams shutdown ─────────────────────────────

fn e4_sibling_teams(sb: &Sandbox, bin: &Path) -> Vec<Step> {
    sb.team("alpha", "alpha", &["aworker"]);
    sb.team("beta", "beta", &["bworker"]);
    let ws = sb.ws();
    let alpha = sb.run(bin, &["start", "--from", "./alpha", "--workspace", &ws, "--team", "alpha", "--json"]);
    assert_ok(&alpha);
    let beta = sb.run(bin, &["start", "--from", "./beta", "--workspace", &ws, "--team", "beta", "--json"]);
    assert_ok(&beta);
    let bare = sb.run(bin, &["shutdown", "--json"]);
    assert_eq!(bare.code, Some(2), "bare shutdown with two alive teams must refuse as usage\n{}", bare.context());
    let scoped = sb.run(bin, &["shutdown", "--team", "alpha", "--json"]);
    assert_ok(&scoped);
    let beta_status = sb.run(bin, &["status", "--team", "beta", "--json"]);
    assert_eq!(node_status(&beta_status, "bworker").as_deref(), Some("running"), "{}", beta_status.context());
    let alpha_status = sb.run(bin, &["status", "--team", "alpha", "--json"]);
    assert_eq!(node_status(&alpha_status, "aworker").as_deref(), Some("stopped"), "{}", alpha_status.context());
    let last = sb.run(bin, &["shutdown", "--team", "beta", "--json"]);
    assert_ok(&last);
    vec![exact(alpha), exact(beta), exact(bare), exact(scoped), exact(beta_status), exact(alpha_status), exact(last)]
}

#[test]
fn e4_sibling_teams_scoped_and_bare_shutdown() {
    differential("e4", e4_sibling_teams);
}

// ───────────────────────────── E5 · agent ops ─────────────────────────────

fn e5_agent_ops(sb: &Sandbox, bin: &Path) -> Vec<Step> {
    sb.team("team", "demo", &["worker"]);
    let ws = sb.ws();
    let start = sb.run(bin, &["start", "--from", "./team", "--workspace", &ws, "--team", "demo", "--json"]);
    assert_ok(&start);
    let remove_json = sb.run(bin, &["agent", "remove", "worker", "--team", "demo", "--json"]);
    assert_refused(&remove_json);
    let command = remove_json.json()["command"].as_str().unwrap_or_default().to_string();
    assert!(
        command.starts_with("team-agent remove-agent worker --workspace ") && command.contains("--confirm"),
        "remove refusal must carry the exact rerun command\n{}",
        remove_json.context()
    );
    let remove_human = sb.run(bin, &["agent", "remove", "worker", "--team", "demo"]);
    assert_ne!(remove_human.code, Some(0), "{}", remove_human.context());
    let reset = sb.run(bin, &["agent", "reset", "worker", "--team", "demo", "--json"]);
    assert_eq!(reset.code, Some(2), "{}", reset.context());
    let clone = sb.run(bin, &["agent", "clone", "worker", "--as", "w2", "--team", "demo", "--json"]);
    assert_ok(&clone);
    let fork = sb.run(bin, &["agent", "fork", "worker", "--as", "w3", "--team", "demo", "--json"]);
    assert_refused(&fork);
    let legacy_remove = sb.run(bin, &["remove-agent", "w2", "--team", "demo", "--json"]);
    let shutdown = sb.run(bin, &["shutdown", "--team", "demo", "--json"]);
    assert_ok(&shutdown);
    vec![
        exact(start),
        exact(remove_json),
        exact(remove_human),
        exact(reset),
        exact(clone),
        exact(fork),
        exact(legacy_remove),
        exact(shutdown),
    ]
}

#[test]
fn e5_agent_ops_refusals_and_clone_in_a_quoted_workspace() {
    // The workspace path carries a space and an apostrophe, so the refusal's rerun
    // command exercises the verbatim-moved `remove_agent_command` quoting.
    differential("it's a ws", e5_agent_ops);
}

// ───────────────────────────── E6 · leader port ─────────────────────────────

fn e6_leader_port(sb: &Sandbox, bin: &Path) -> Vec<Step> {
    sb.team("team", "demo", &["worker"]);
    let ws = sb.ws();
    let start = sb.run(bin, &["start", "--from", "./team", "--workspace", &ws, "--team", "demo", "--json"]);
    assert_ok(&start);
    let claim = sb.run(bin, &["claim-leader", "--team", "demo", "--json"]);
    assert_ok(&claim);
    let claim_human = sb.run(bin, &["claim-leader", "--team", "demo"]);
    let leaders = sb.run(bin, &["leaders", "--json"]);
    assert!(leaders.stdout.contains("\"schema\":\"team-agent.leaders.v2\""), "{}", leaders.context());
    let prune = sb.run(bin, &["leaders", "--prune", "--dry-run", "--json"]);
    assert_ok(&prune);
    let shutdown = sb.run(bin, &["shutdown", "--json"]);
    assert_ok(&shutdown);
    vec![exact(start), exact(claim), exact(claim_human), exact(leaders), exact(prune), exact(shutdown)]
}

#[test]
fn e6_leader_port_claim_and_registry() {
    differential("e6", e6_leader_port);
}

// ───────────────────────────── E7 · typed prepared dispatch ─────────────────────────────

const CATALOG: &[&str] = &[
    "start", "stop", "team", "agent", "send", "migrate", "schedule", "status", "models", "locate", "inbox",
    "restart", "shutdown", "add-agent", "start-agent", "stop-agent", "reset-agent", "clone-agent",
    "fork-agent", "remove-agent", "leaders", "doctor", "approvals", "route", "leader-prompt", "profile",
    "install-skill", "claim-leader", "kiro", "pi", "codex", "claude", "copilot", "grok",
];

/// The 21 verbs `dispatch_prepared` handles (DEV-PLAN §3.3).
const PREPARED: &[&str] = &[
    "send", "locate", "migrate", "schedule", "status", "shutdown", "restart", "stop-agent", "reset-agent",
    "clone-agent", "fork-agent", "remove-agent", "claim-leader", "approvals", "inbox", "doctor", "leaders",
    "models", "kiro", "install-skill", "profile",
];

fn e7_dispatch(sb: &Sandbox, bin: &Path) -> Vec<Step> {
    let mut steps = Vec::new();
    for verb in CATALOG {
        let run = sb.run(bin, &[verb, "--help"]);
        assert_eq!(run.code, Some(0), "{verb} --help\n{}", run.context());
        steps.push(exact(run));
    }
    for verb in PREPARED {
        for tail in [&["--t7s2-not-a-flag"][..], &["--t7s2-not-a-flag", "--json"]] {
            let mut argv = vec![*verb];
            argv.extend_from_slice(tail);
            let run = sb.run(bin, &argv);
            assert!(matches!(run.code, Some(1 | 2)), "{argv:?} must refuse\n{}", run.context());
            steps.push(exact(run));
        }
    }
    for argv in [&["wait", "--help"][..], &["wait"], &["attach-app-server-leader", "--help"], &["attach-app-server-leader"]] {
        let run = sb.run(bin, argv);
        assert_ne!(run.code, Some(0), "machine verb {argv:?} never succeeds without input\n{}", run.context());
        steps.push(exact(run));
    }
    steps
}

#[test]
fn e7_typed_prepared_dispatch_matches_for_every_verb() {
    differential("e7", e7_dispatch);
}

// ───────────────────────────── normaliser self-check ─────────────────────────────

#[test]
fn normalizer_tokens_paths_ids_and_masks_volatile_fields() {
    let sb = Sandbox::new("it's norm");
    let bin = Path::new("/opt/bin/team-agent-x");
    let n = Normalizer::new(&sb, bin);
    let ws = sb.ws();
    let raw = serde_json::json!({
        "a": format!("{ws}/x"),
        "q": format!("'{}'", ws.replace('\'', "'\\''")),
        "t": "/private/tmp/tat-12-3/tmux-501/ta-0123abcd4567",
        "id": "inbox-77-123",
        "activity": "idle",
        "b": "/opt/bin/team-agent-x fake-worker",
    })
    .to_string();
    let out = n.stream(&raw, Compare::Exact);
    assert!(out.contains("\"{WS}/x\""), "{out}");
    assert!(out.contains("\"'{WS}'\""), "{out}");
    assert!(out.contains("{TMUX}/tmux-#/ta-<hex>"), "{out}");
    assert!(out.contains("\"inbox-#-#\""), "{out}");
    assert!(out.contains("\"<volatile>\""), "{out}");
    assert!(out.contains("{BIN} fake-worker"), "{out}");
    let shaped = n.stream("{\"k\":[1,2],\"ok\":true,\"s\":\"x\"}", Compare::Shape);
    assert_eq!(shaped, "{\n  \"k\": [\n    \"string\"\n  ],\n  \"ok\": true,\n  \"s\": \"string\"\n}");
    let keyed = n.stream(&format!("{{\"{ws}\": 1}}"), Compare::Exact);
    assert_eq!(keyed, "{\n  \"{WS}\": \"#\"\n}");
    assert_eq!(n.stream("ok: True\npid: 42 at /x\n", Compare::Shape), "ok:\npid:");
}
