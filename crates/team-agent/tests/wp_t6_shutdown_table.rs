//! Behavioral pins for the read-only shutdown snapshot. Only the sampled table is
//! scripted: PID liveness, birth identity, real argv, and the CLI remain real.
#![cfg(any(target_os = "macos", target_os = "linux"))]

#[path = "support/proc_guard.rs"]
mod proc_guard;

use proc_guard::FixtureGroup;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::env;
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const TABLE: &str = "pid=,ppid=,pgid=,sess=,command=";
const TREE: &str = r#"#!/bin/sh
trap '' TERM
printf '%s\n' "$$"
depth=$1; shift
if [ "$depth" -gt 1 ]; then
    /bin/sh "$0" "$((depth - 1))" "$@"
fi
IFS= read -r unused
"#;
const TMUX: &str = r#"#!/bin/sh
printf '%s\n' "$*" >> "$CASE/tmux.calls"
case "$1" in -S|-L) shift 2;; esac
case "$1" in
list-panes) [ ! -s "$CASE/panes" ] || exec cat "$CASE/panes";;
list-sessions|list-windows) exit 0;;
*) exit 1;;
esac
"#;

fn read(path: impl AsRef<Path>) -> String {
    fs::read_to_string(path).unwrap()
}
fn executable(path: &Path, script: &str) {
    fs::write(path, script).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}
fn real_ps() -> PathBuf {
    env::split_paths(&env::var_os("PATH").unwrap())
        .map(|p| p.join("ps"))
        .find(|p| p.is_file())
        .expect("fixture requires ps")
        .canonicalize()
        .unwrap()
}
fn birth(pid: u32) -> String {
    team_agent_contract::host::process::process_birth_identity(pid).expect("fixture birth identity")
}
fn row(pid: u32, parent: u32, label: &str) -> String {
    format!("{pid} {parent} 91 92 {label}\n")
}
fn record(pid: u32, parent: u32, label: &str) -> Value {
    json!({"pid":pid,"ppid":parent,"pgid":91,"session":92,"command":label})
}
fn carrier(pid: u32) -> Value {
    json!({"id":pid.to_string(),"pane_pid":pid,"pane_birth_identity":birth(pid),"status":"idle"})
}

struct Case {
    ws: PathBuf,
    groups: Vec<FixtureGroup>,
    pids: BTreeSet<u32>,
    real_ps: PathBuf,
}
impl Drop for Case {
    fn drop(&mut self) {
        self.groups.clear(); // SIGKILL owned marked groups, then wait for their leaders.
        let _ = fs::remove_dir_all(&self.ws);
    }
}
impl Case {
    fn new(tag: &str) -> Self {
        let base = env::var_os("TEAM_AGENT_TEST_TMP")
            .map(PathBuf::from)
            .unwrap_or_else(env::temp_dir);
        let base = base.canonicalize().unwrap();
        let ws = (0..100)
            .find_map(|i| {
                let p = base.join(format!("t6{}-{tag}-{i}", std::process::id()));
                match fs::create_dir(&p) {
                    Ok(()) => Some(p),
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => None,
                    Err(e) => panic!("create fixture: {e}"),
                }
            })
            .expect("private test root");
        let c = Self {
            ws,
            groups: vec![],
            pids: BTreeSet::new(),
            real_ps: real_ps(),
        };
        assert!(
            c.ws.join("s").as_os_str().len() < 103,
            "private socket path length"
        );
        for dir in ["bin", "home", "tmp", "tm", ".team/runtime"] {
            fs::create_dir_all(c.ws.join(dir)).unwrap();
        }
        std::os::unix::fs::symlink(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/wp_t6/ps"),
            c.ws.join("bin/ps"),
        )
        .unwrap();
        for (name, script) in [("tmux", TMUX), ("tree", TREE)] {
            executable(&c.ws.join("bin").join(name), script);
        }
        c.put("panes", "");
        c
    }
    fn put(&self, name: &str, contents: &str) {
        fs::write(self.ws.join(name), contents).unwrap();
    }
    fn cmd(&self, program: &str) -> Command {
        let mut cmd = Command::new(program);
        let path = env::join_paths(
            std::iter::once(self.ws.join("bin"))
                .chain(env::split_paths(&env::var_os("PATH").unwrap())),
        )
        .unwrap();
        cmd.env_clear()
            .env("PATH", path)
            .env("HOME", self.ws.join("home"))
            .env("LANG", "C")
            .env("TMPDIR", self.ws.join("tmp"))
            .env("TMUX_TMPDIR", self.ws.join("tm"))
            .env("TEAM_AGENT_TEST_TMP", self.ws.join("tmp"))
            .env("CASE", &self.ws)
            .env("REAL_PS", &self.real_ps)
            .current_dir(&self.ws);
        cmd
    }
    fn tree<const N: usize>(&mut self) -> [u32; N] {
        let mut cmd = self.cmd("/bin/sh");
        cmd.arg(self.ws.join("bin/tree"))
            .arg(N.to_string())
            .arg("--workspace")
            .arg(&self.ws)
            .stdout(Stdio::piped());
        let mut g = FixtureGroup::spawn(&mut cmd, &self.ws, Duration::from_secs(22));
        let mut lines = BufReader::new(g.stdout.take().unwrap()).lines();
        let ids = std::array::from_fn(|_| {
            lines
                .next()
                .expect("fixture TERM-ignore readiness")
                .unwrap()
                .parse()
                .unwrap()
        });
        assert_eq!(g.id(), ids[0], "owned root handshake");
        self.groups.push(g);
        for pid in ids {
            assert!(self.pids.insert(pid) && pid > 1, "fixture PID reused");
        }
        ids
    }
    fn state(&self, roots: &[u32], sibling: Option<u32>) {
        let agents = roots
            .iter()
            .map(|&p| (p.to_string(), carrier(p)))
            .collect::<serde_json::Map<_, _>>();
        let alpha = json!({"team_key":"alpha","session_name":"alpha-session","status":"running","agents":agents,
            "tmux_socket":self.ws.join("s"),"is_external_leader":true});
        let mut data = alpha.clone();
        data["active_team_key"] = json!("alpha");
        data["teams"] = json!({"alpha":alpha});
        if let Some(s) = sibling {
            data["teams"]["beta"] =
                json!({"team_key":"beta","status":"running","agents":{"peer":carrier(s)}});
        }
        self.put(".team/runtime/state.json", &data.to_string());
    }
    fn table(&self, n: usize, body: String) {
        self.put(&format!("table.{n}"), &body);
    }
    fn allow(&self, pid: u32) {
        assert!(
            self.pids.contains(&pid),
            "pre-shutdown: non-fixture PID {pid} in process input"
        );
    }
    fn check_live(&self, pid: u32) {
        let out = Command::new(&self.real_ps)
            .args(["-p", &pid.to_string(), "-o", "stat="])
            .output()
            .unwrap();
        let stat = String::from_utf8(out.stdout).unwrap();
        assert!(
            out.status.success() && !stat.trim().is_empty() && !stat.contains('Z'),
            "expected fixture survivor {pid}, stat={stat:?}"
        );
    }
    fn run(&self, expected_samples: &[usize], audit_root: Option<u32>) -> (Value, Vec<Value>) {
        for item in fs::read_dir(&self.ws).unwrap().map(Result::unwrap) {
            let n = item.file_name();
            let n = n.to_str().unwrap();
            if n.starts_with("table.") || n.starts_with("forward.") {
                for pid in read(item.path())
                    .lines()
                    .filter_map(|s| s.split_whitespace().next()?.parse().ok())
                {
                    self.allow(pid);
                }
            }
        }
        let mut cmd = self.cmd(env!("CARGO_BIN_EXE_team-agent"));
        cmd.args(["stop", "--workspace"])
            .arg(&self.ws)
            .args(["--team", "alpha", "--json"])
            .stdin(Stdio::null())
            .stdout(File::create(self.ws.join("out")).unwrap())
            .stderr(File::create(self.ws.join("err")).unwrap());
        let start = Instant::now();
        let mut cli = cmd.spawn().unwrap();
        let status = loop {
            if let Some(status) = cli.try_wait().unwrap() {
                break status;
            }
            if start.elapsed() >= Duration::from_secs(8) {
                let _ = cli.kill();
                let _ = cli.wait();
                panic!("stop did not exit (cycle or stalled CLI)");
            }
            std::thread::sleep(Duration::from_millis(10)); // deadline polling only
        };
        let stdout = read(self.ws.join("out"));
        let stderr = read(self.ws.join("err"));
        let envelope: Value = serde_json::from_str(&stdout)
            .unwrap_or_else(|_| panic!("missing stop receipt: {stdout} {stderr}"));
        // `team-agent stop` without an agent runs the team shutdown as its single step.
        let v = envelope
            .pointer("/steps/0")
            .cloned()
            .unwrap_or_else(|| panic!("stop did not run the team shutdown step: {envelope} {stderr}"));
        let events: Vec<Value> = read(self.ws.join(".team/logs/events.jsonl"))
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let audits: Vec<_> = events
            .iter()
            .filter(|e| e["event"] == "transport.pre_kill_audit")
            .collect();
        for a in &audits {
            for target in a["targets"].as_array().expect("audit targets") {
                let p: u32 = target
                    .as_str()
                    .and_then(|s| s.parse().ok())
                    .expect("audit target not a fixture PID");
                assert!(
                    self.pids.contains(&p),
                    "post-shutdown: non-fixture PID {p} in audit"
                );
            }
        }
        match audit_root {
            Some(r) => {
                assert_eq!(audits.len(), 1, "expected single owned signal audit");
                assert_eq!(audits[0]["action"], "signal-pid");
                assert_eq!(audits[0]["targets"], json!([r.to_string()]));
            }
            None => assert!(audits.is_empty(), "unexpected pre-kill audit {audits:?}"),
        }
        for &p in &self.pids {
            self.check_live(p);
        }
        assert_eq!(status.code(), Some(1), "receipt: {v}; stderr: {stderr}");
        assert_eq!(v["ok"], false, "{v}");
        assert_eq!(
            v.get("probe_timeout"),
            Some(&Value::Null),
            "{v}; events: {events:?}"
        );
        assert_eq!(envelope["scope"]["team"], "alpha", "{envelope}");
        assert!(v.get("team").is_none(), "{v}");
        let samples = read(self.ws.join("samples"))
            .chars()
            .map(|c| c.to_digit(10).expect("numeric sample marker") as usize)
            .collect::<Vec<_>>();
        assert_eq!(
            samples, expected_samples,
            "table calls and preceding signal-audit counts"
        );
        (v, events)
    }
    fn verify(&self, expected: Value, samples: &[usize], audit_root: Option<u32>) {
        let (v, events) = self.run(samples, audit_root);
        assert_eq!(
            v["residuals"]["processes"], expected,
            "ordered post-verify residuals"
        );
        assert_eq!(v["status"], "failed", "{v}");
        assert_eq!(v["phase"], "handler");
        assert!(v["handler_phase"].is_null());
        assert_eq!(v["probe_degraded"], false);
        assert_eq!(v["verification_degraded"], false);
        assert!(!events
            .iter()
            .any(|e| e["event"] == "shutdown.process_probe_failed"));
    }
}
const QUIET: &[usize] = &[0, 0, 0];

#[test]
fn nested_rows_and_live_root_fallback() {
    let mut t = Case::new("a");
    let [r, c, l] = t.tree();
    let [f] = t.tree();
    let [other] = t.tree();
    t.state(&[r, f], None);
    t.table(
        3,
        row(l, c, "leaf") + &row(other, 0, "outside") + &row(r, 0, "root") + &row(c, r, "child"),
    );
    t.verify(
        json!([record(l,c,"leaf"),record(r,0,"root"),record(c,r,"child"),
        {"pid":f,"ppid":0,"pgid":null,"session":null,"command":""}]),
        QUIET,
        None,
    );
}

#[test]
fn excludes_sibling_and_unverified_pane_trees() {
    let mut t = Case::new("b");
    let [r, c] = t.tree();
    let [s, sc] = t.tree();
    let [u, uc] = t.tree();
    t.state(&[r], Some(s));
    t.put(
        "panes",
        &[
            "%91",
            "foreign",
            "0",
            "unregistered",
            "0",
            "tty",
            "sh",
            "1",
            t.ws.to_str().unwrap(),
            "0",
            "0",
            &u.to_string(),
            "",
        ]
        .join("__TA_FIELD__"),
    );
    t.table(
        1,
        row(sc, s, "peer child")
            + &row(uc, u, "pane child")
            + &row(s, 0, "sibling")
            + &row(u, 0, "pane"),
    );
    t.table(
        3,
        row(sc, s, "peer child")
            + &row(uc, u, "pane child")
            + &row(c, r, "child")
            + &row(s, r, "sibling")
            + &row(r, 0, "root")
            + &row(u, r, "pane"),
    );
    t.verify(
        json!([record(c, r, "child"), record(r, 0, "root")]),
        QUIET,
        None,
    );
    let endpoint = t.ws.join("s");
    assert!(
        read(t.ws.join("tmux.calls"))
            .lines()
            .any(|s| s.starts_with(&format!("-S {} list-panes -a -F ", endpoint.display()))),
        "private pane listing not served"
    );
}

#[test]
fn nonzero_ps_degrades_all_three_phases() {
    let mut t = Case::new("c");
    let [p] = t.tree();
    t.state(&[], None);
    t.put("fail", "");
    for i in 1..=3 {
        t.table(i, row(p, 0, "partial stdout"));
    }
    let (v, events) = t.run(QUIET, None);
    assert_eq!(v["status"], "partial");
    assert_eq!(v["handler_phase"], "os_probe");
    assert_eq!(v["residuals"]["processes"], json!([]));
    assert_eq!(v["probe_degraded"], true);
    assert_eq!(v["verification_degraded"], true);
    let failures = events
        .iter()
        .filter(|e| e["event"] == "shutdown.process_probe_failed")
        .map(|e| {
            assert_eq!(e["probe"], "ps_table");
            assert_eq!(e["error"], "ps exited with status Some(23)");
            e["phase"].as_str().unwrap()
        })
        .collect::<Vec<_>>();
    assert_eq!(failures, ["entry", "residual_round", "post_verify"]);
    let end = events
        .iter()
        .filter(|e| e["event"] == "lifecycle.shutdown")
        .collect::<Vec<_>>();
    assert_eq!(end.len(), 1);
    assert_eq!(v["phase"], "handler");
    assert_eq!(end[0]["phase"], v["handler_phase"]);
    for k in ["status", "verification_degraded"] {
        assert_eq!(end[0][k], v[k]);
    }
}

#[test]
fn partial_success_keeps_valid_rows_and_optional_nulls() {
    let mut t = Case::new("d");
    let [r, c] = t.tree();
    t.state(&[r], None);
    t.table(
        3,
        format!("bad {r} 1 2 junk\n{c} {r} ? ? two    words\n{c} bad 1 2 junk\n")
            + &row(r, 0, "root"),
    );
    t.verify(json!([{"pid":c,"ppid":r,"pgid":null,"session":null,"command":"two words"},record(r,0,"root")]),QUIET,None);
}

#[test]
fn one_escalation_sample_in_one_nonempty_round() {
    let mut t = Case::new("e");
    let [r] = t.tree();
    t.state(&[r], None);
    t.put("forward.2", &r.to_string());
    t.table(5, row(r, 0, "fresh verify"));
    let snapshot = Command::new(&t.real_ps)
        .args(["-axo", TABLE])
        .output()
        .unwrap();
    assert!(snapshot.status.success(), "real ps table unavailable");
    let filtered: Vec<u32> = String::from_utf8_lossy(&snapshot.stdout)
        .lines()
        .filter_map(|s| s.split_whitespace().next()?.parse().ok())
        .filter(|&p| p == r)
        .collect();
    assert_eq!(filtered, [r], "allowlisted real ps row missing");
    t.allow(filtered[0]);
    t.verify(
        json!([record(r, 0, "fresh verify")]),
        &[0, 0, 1, 1, 1],
        Some(r),
    );
}

#[test]
fn cyclic_parent_observation_terminates() {
    let mut t = Case::new("f");
    let [r, c] = t.tree();
    let [f] = t.tree();
    t.state(&[r], None);
    let padding = row(f, 0, "pad").repeat(65_536); // One full scan per push even if cycle detection regresses.
    t.table(3, row(c, r, "child") + &row(r, c, "root") + &padding);
    t.verify(
        json!([record(c, r, "child"), record(r, c, "root")]),
        QUIET,
        None,
    );
}
