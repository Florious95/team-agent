//! Public B0 status, doctor and MCP observation contracts (Unix sampling adapter).
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#[path = "support/proc_guard.rs"]
mod proc_guard;
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    os::unix::{fs::symlink, process::ExitStatusExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
    time::{Duration, Instant},
};

const BIN: &str = env!("CARGO_BIN_EXE_team-agent");
const WAIT: Duration = Duration::from_secs(15);
const FIX: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/wp_t8");
static SEQ: AtomicUsize = AtomicUsize::new(0);
type Tree = BTreeMap<PathBuf, (char, Vec<u8>)>;
fn tree(root: &Path) -> Tree {
    fn walk(root: &Path, dir: &Path, t: &mut Tree) {
        for item in fs::read_dir(dir).unwrap() {
            let item = item.unwrap();
            let path = item.path();
            let ty = item.file_type().unwrap();
            let v = if ty.is_dir() {
                ('d', vec![])
            } else if ty.is_symlink() {
                (
                    'l',
                    fs::read_link(&path)
                        .unwrap()
                        .as_os_str()
                        .as_encoded_bytes()
                        .to_vec(),
                )
            } else {
                ('f', fs::read(&path).unwrap())
            };
            t.insert(path.strip_prefix(root).unwrap().to_owned(), v);
            if ty.is_dir() {
                walk(root, &path, t)
            }
        }
    }
    let mut out = Tree::new();
    walk(root, root, &mut out);
    out
}
fn assert_tree(a: &Tree, b: &Tree) {
    let delta: Vec<_> = a
        .keys()
        .chain(b.keys())
        .filter(|k| a.get(*k) != b.get(*k))
        .collect();
    assert!(delta.is_empty(), "unexpected file effects: {delta:?}");
}
struct Fixture {
    root: PathBuf,
    ws: PathBuf,
    ctl: PathBuf,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}
fn seat(ep: &str, pane: &str, provider: &str) -> Value {
    json!({"status":"running","provider":provider,"model":"fixture-model","effort":"high","mcp_ready":true,"process_started":true,"window_name":"work","pane_id":pane,"tmux_socket":ep})
}
fn team(key: &str, agents: Value) -> Value {
    json!({"team_key":key,"status":"running","legacy_alias":"first-name","tmux_socket":"a","session_name":"crew","leader_receiver":{"status":"attached","pane_id":"%9"},"agents":agents})
}
impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().canonicalize().unwrap().join(format!(
            "t8-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        let ws = root.join("ws");
        let ctl = root.join("ctl");
        for d in [
            &ws.join(".team/runtime"),
            &ctl,
            &root.join("bin"),
            &root.join("home"),
            &root.join("tmp"),
            &root.join("tmux"),
        ] {
            fs::create_dir_all(d).unwrap();
        }
        for name in ["tmux", "ps"] {
            let dst = root.join("bin").join(name);
            symlink(Path::new(FIX).join(format!("{name}.sh")), dst).unwrap();
        }
        // Tool servers run each call as the `team-agent` on PATH.
        symlink(BIN, root.join("bin/team-agent")).unwrap();
        let f = Self { root, ws, ctl };
        f.put(
            "panes.a",
            "crew\twork\t%1\t5000101\tpi\ncrew\twork\t%2\t5000102\tsh\n",
        );
        f.put("table", "5000101 0 S pi\n5000102 0 S sh\n");
        f.seed(json!({"amber":seat("a","%1","pi")}), false);
        f
    }
    fn put(&self, n: &str, s: &str) {
        fs::write(self.ctl.join(n), s).unwrap();
    }
    fn seed(&self, agents: Value, multi: bool) {
        let a = team("alpha", agents);
        let mut root = a.clone();
        root["active_team_key"] = json!("alpha");
        root["teams"] = json!({"alpha":a});
        if multi {
            let mut b = team("beta", json!({"sibling_only":seat("b","%1","fake")}));
            b["legacy_alias"] = json!("sibling-alias");
            root = b.clone();
            root["active_team_key"] = json!("beta");
            root["teams"] = json!({"alpha":a,"beta":b});
        }
        fs::write(
            self.ws.join(".team/runtime/state.json"),
            serde_json::to_vec(&root).unwrap(),
        )
        .unwrap();
    }
    fn cmd(&self, exe: impl AsRef<std::ffi::OsStr>) -> Command {
        let mut c = Command::new(exe);
        let tmp = self.root.join("tmp");
        c.current_dir(&self.ws)
            .env_clear()
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", self.root.join("bin").display()),
            )
            .env("HOME", self.root.join("home"))
            .env("TMPDIR", &tmp)
            .env("TEMP", &tmp)
            .env("TMP", &tmp)
            .env("TMUX_TMPDIR", self.root.join("tmux"))
            .env("TEAM_AGENT_TEST_TMP", tmp)
            .env("LC_ALL", "C")
            .env("CTL", &self.ctl)
            .env("FIX_UID", unsafe { libc::geteuid() }.to_string())
            .env("SEAT_PID", std::process::id().to_string());
        c
    }
    fn run(&self, mut c: Command, input: &str) -> (i32, String, String) {
        let file = |name| fs::File::create(self.ctl.join(name)).unwrap();
        c.stdin(Stdio::piped())
            .stdout(file("out"))
            .stderr(file("err"));
        let label = format!("{:?}", c.get_args());
        let mut child = c.spawn().unwrap();
        self.put("last_pid", &child.id().to_string());
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        let start = Instant::now();
        let status = loop {
            if let Some(s) = child.try_wait().unwrap() {
                break s;
            }
            if start.elapsed() > WAIT {
                let _ = child.kill();
                let _ = child.wait();
                panic!("child deadline exceeded (not a product verdict): {label}");
            }
            std::thread::sleep(Duration::from_millis(2));
        };
        (
            status
                .code()
                .unwrap_or_else(|| panic!("child signal: {label} {status}")),
            fs::read_to_string(self.ctl.join("out")).unwrap(),
            fs::read_to_string(self.ctl.join("err")).unwrap(),
        )
    }
    fn cli(&self, args: &[&str]) -> (i32, String, String) {
        let mut c = self.cmd(BIN);
        c.args(args).arg("--workspace").arg(&self.ws);
        self.run(c, "")
    }
    fn logs(&self, n: &str) -> Vec<String> {
        fs::read_to_string(self.ctl.join(n))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }
    fn inputs(&self) -> Tree {
        let mut all = Tree::new();
        for name in ["ws", "home", "tmp", "tmux"] {
            for (k, v) in tree(&self.root.join(name)) {
                all.insert(Path::new(name).join(k), v);
            }
        }
        all
    }
}
// Golden data is compared, not regenerated. Each template variable denotes an exact token.
fn golden(key: &str, actual: Value) {
    let key = match key {
        "one_team" | "summary" | "detail" => "one",
        "many_team" => "many",
        "rpc_alias" | "rpc_multi" => "rpc_single",
        "doctor_z" => "doctor_t",
        "orphan_scan_failure" => "orphans",
        key => key,
    };
    let data: Value = serde_json::from_str(include_str!("fixtures/wp_t8/baseline.json")).unwrap();
    assert_eq!(actual, *data.get(key).expect("missing B0 golden"), "{key}");
}
fn token(s: &str, from: &str, to: &str) -> String {
    let mut n = 0;
    let mut tail = 0;
    let mut out = String::new();
    for (i, _) in s.match_indices(from) {
        let j = i + from.len();
        if !s[..i].ends_with(char::is_alphanumeric) && !s[j..].starts_with(char::is_alphanumeric) {
            out.push_str(&s[tail..i]);
            out.push_str(to);
            tail = j;
            n += 1;
        }
    }
    assert!(n > 0, "missing exact token {from:?}");
    out.push_str(&s[tail..]);
    out
}
fn cli_case(f: &Fixture, key: &str, args: &[&str]) {
    let before = f.inputs();
    let (rc, mut out, mut err) = f.cli(args);
    let ws = f.ws.to_str().unwrap();
    if out.contains(ws) {
        out = token(&out, ws, "<WS>");
    }
    if err.contains(ws) {
        err = token(&err, ws, "<WS>");
    }
    golden(key, json!([rc, out, err]));
    assert_tree(&before, &f.inputs());
}
#[test]
fn cli_status_bytes() {
    let f = Fixture::new();
    for (tag, c) in [
        ("one", vec!["status"]),
        ("one_team", vec!["team", "status"]),
        ("summary", vec!["status", "--summary"]),
        ("detail", vec!["status", "--detail"]),
        ("json", vec!["status", "--json"]),
        ("detail_json", vec!["status", "--detail", "--json"]),
        ("unknown", vec!["status", "missing"]),
        ("unknown_json", vec!["status", "missing", "--json"]),
        ("bad_flag", vec!["status", "--no-such-flag"]),
        ("conflict", vec!["status", "--summary", "--json"]),
        ("agent_conflict", vec!["status", "--summary", "amber"]),
    ] {
        cli_case(&f, tag, &c);
    }
    f.seed(
        json!({"amber":seat("a","%1","pi"),"blue":seat("a","%2","fake")}),
        false,
    );
    for (tag, c) in [
        ("many", vec!["status"]),
        ("many_team", vec!["team", "status"]),
        ("many_json", vec!["status", "--json"]),
        ("agent", vec!["status", "blue"]),
    ] {
        cli_case(&f, tag, &c);
    }
}

#[test]
fn scoped_child() {
    let Ok(mode) = std::env::var("T8_SCOPED_CHILD") else {
        return;
    };
    let ws = std::env::current_dir().unwrap();
    let state: Value =
        serde_json::from_slice(&fs::read(ws.join(".team/runtime/state.json")).unwrap()).unwrap();
    let value = team_agent::cli::status_port::status_scoped(
        &ws,
        &state,
        Some("alpha"),
        mode != "full",
        mode == "detail",
    )
    .unwrap();
    println!("<<<T8-DOCUMENT-BEGIN>>>{value}<<<T8-DOCUMENT-END>>>");
}
#[test]
fn scoped_compact_full_detail() {
    let f = Fixture::new();
    fs::write(
        f.ws.join(".team/runtime/coordinator_tick.json"),
        br#"{"host_boot_id":"old-fixture-boot"}"#,
    )
    .unwrap();
    let exe = std::env::current_exe().unwrap().canonicalize().unwrap();
    for mode in ["compact", "full", "detail"] {
        let before = f.inputs();
        let mut c = f.cmd(&exe);
        c.args(["--exact", "scoped_child", "--nocapture"])
            .env("T8_SCOPED_CHILD", mode);
        c.env("TEAM_AGENT_TEST_HOST_BOOT_ID", "t8-fixture-boot");
        let (rc, out, err) = f.run(c, "");
        assert_eq!((rc, err), (0, String::new()));
        let (_, after) = out
            .split_once("<<<T8-DOCUMENT-BEGIN>>>")
            .expect("missing scoped document start");
        let (doc, rest) = after
            .split_once("<<<T8-DOCUMENT-END>>>")
            .expect("missing scoped document end");
        assert!(!rest.contains("<<<T8-DOCUMENT"));
        let mut doc = doc.to_string();
        if mode != "compact" {
            doc = token(&doc, exe.to_str().unwrap(), "<TEST_EXE>");
            doc = token(
                &doc,
                &format!(r#""binary_version":"{}""#, env!("CARGO_PKG_VERSION")),
                r#""binary_version":"<PKG_VERSION>""#,
            );
        }
        if doc.contains(f.ws.to_str().unwrap()) {
            doc = token(&doc, f.ws.to_str().unwrap(), "<WS>");
        }
        let parsed: Value = serde_json::from_str(&doc).unwrap();
        if mode != "compact" {
            assert_eq!(
                parsed.pointer("/runtime/issues/0/current_host_boot_id"),
                Some(&json!("t8-fixture-boot"))
            );
            assert_eq!(parsed["tmux_session_present"], true);
            assert_eq!(parsed["all_spawned"], true);
        }
        let literal = if mode == "compact" {
            include_str!("fixtures/wp_t8/scoped-compact.json")
        } else {
            include_str!("fixtures/wp_t8/scoped-full.json")
        };
        assert_eq!(
            doc,
            literal.strip_suffix('\n').unwrap(),
            "{mode} projection"
        );
        assert_tree(&before, &f.inputs());
    }
}

#[test]
fn endpoint_batches_and_classification() {
    let f = Fixture::new();
    let mut stopped = seat("a", "%3", "pi");
    stopped["status"] = json!("stopped");
    // Same session/window/pane as "t"; provider attribution must be socket-local.
    let mut shell = seat("b", "%1", "claude");
    shell["provider_process_dead"] = json!(true);
    f.seed(json!({"t":seat("a","%1","pi"),"z":seat("a","%2","pi"),"stopped":stopped,"shell":shell,"no_pid":seat("c","%1","pi")}),false);
    f.put("panes.a","crew\twork\t%1\t5000101\tpi\ncrew\twork\t%2\t5000102\tpi\ncrew\twork\t%3\t5000103\tsh\ncrew\twork\t%4\t5000103\tsh\n");
    f.put("panes.b", "crew\twork\t%1\t5000201\tsh\n");
    f.put("panes.c", "crew\twork\t%1\t\tsh\n");
    f.put(
        "table",
        "5000101 0 T pi\n5000102 0 Z pi\n5000103 0 S sh\n5000201 0 S sh\n",
    );
    let b = f.inputs();
    let (rc, out, err) = f.cli(&["status", "--json"]);
    assert_eq!((rc, err), (0, String::new()));
    let mut lists = f.logs("lists");
    lists.sort();
    assert_eq!(lists, ["a", "b", "c"]);
    let mut ps = f.logs("batches");
    ps.sort();
    assert_eq!(ps, ["5000101,5000102,5000103", "5000201"]);
    golden(
        "processes",
        json!(token(&out, f.ws.to_str().unwrap(), "<WS>")),
    );
    assert_tree(&b, &f.inputs());

    // A shell in front of a live Pi pane says nothing: without a transcript its activity is unknown.
    f.seed(json!({"worker":seat("b","%1","pi")}), false);
    let before = f.inputs();
    let (rc, out, err) = f.cli(&["status", "worker", "--json"]);
    assert_eq!((rc, err), (0, String::new()));
    let result: Value = serde_json::from_str(&out).unwrap();
    let node = &result["nodes"][0];
    assert_eq!(node["runtime_status"], "running");
    assert_eq!(node["activity"], "unknown");
    assert_eq!(node["health"], "unknown");
    assert_tree(&before, &f.inputs());
}

const RPC:&str="{\"jsonrpc\":\"2.0\",\"id\":17,\"method\":\"tools/call\",\"params\":{\"name\":\"get_team_status\",\"arguments\":{}}}\n";
// At B0 L5 holds the input lock for exactly this exercised identity.
/// T6s2 D2: signalling a verified legacy writer may be preceded by exactly one
/// pre-call audit and nothing else. Presence is pinned by t6s2 R8a/E4.
fn accept_retire_audit(expected: &mut Tree, observed: &Tree, ws: &Path, pid: u32) {
    let logs = Path::new("ws/.team/logs");
    let events = logs.join("events.jsonl");
    let Some(('f', bytes)) = observed.get(&events) else {
        return;
    };
    let text = String::from_utf8_lossy(bytes);
    let lines: Vec<&str> = text.lines().collect();
    let audit: Value = lines.first().and_then(|l| serde_json::from_str(l).ok()).unwrap_or(Value::Null);
    let ws = fs::canonicalize(ws).unwrap();
    assert!(
        lines.len() == 1
            && audit["event"] == "transport.pre_kill_audit"
            && audit["caller"] == "coordinator.retire"
            && audit["phase"] == "pre_call"
            && audit["action"] == "signal-pid"
            && audit["workspace"] == *ws.to_string_lossy()
            && audit["targets"]
                .as_array()
                .is_some_and(|t| t.iter().any(|t| t == &json!(pid.to_string()))),
        "status retirement may only append one coordinator.retire pre-call audit naming pid {pid}: {text}"
    );
    expected.insert(logs.to_owned(), ('d', vec![]));
    expected.insert(events, ('f', bytes.clone()));
}
fn input_lock(t: &mut Tree) {
    use sha2::{Digest, Sha256};
    let pid = std::process::id();
    let uid = unsafe { libc::geteuid() };
    let dir = PathBuf::from(format!("tmp/team-agent-input-{uid}"));
    let key = Sha256::digest(format!("0|{pid}|{pid}|a|\0%1").as_bytes());
    t.insert(dir.clone(), ('d', vec![]));
    t.insert(dir.join(format!("{key:x}.lock")), ('f', vec![]));
}
fn timestamp(v: &mut Value, path: &str) {
    let t = v.pointer_mut(path).unwrap();
    chrono::DateTime::parse_from_rfc3339(t.as_str().unwrap()).unwrap();
    *t = json!("<RFC3339>");
}
#[test]
fn mcp_status_scope_and_readiness() {
    for server in ["mcp-tool-once", "mcp-server"] {
        for (tag, multi) in [
            ("single", false),
            ("alias", false),
            ("multi", true),
            ("wrong", true),
            ("missing", true),
        ] {
            let f = Fixture::new();
            let refused = tag == "wrong" || tag == "missing";
            let pid = std::process::id();
            let birth = team_agent_contract::host::process::process_birth_identity(pid).unwrap();
            let mut amber = seat("a", "%1", "pi");
            if tag != "missing" {
                amber["pane_pid"] = json!(pid);
                amber["pane_birth_identity"] = json!(birth);
                // The verified Pi this server descends from.
                amber["pi_occupant"] = json!({"pid": pid, "birth": birth});
            }
            if tag == "wrong" {
                amber["owner_team_id"] = json!("absent");
            }
            f.seed(json!({"amber":amber}), multi);
            let audit = Path::new("ws/.team/logs/events.jsonl");
            let prefix = b"{\"event\":\"prior\"}\n";
            fs::create_dir_all(f.ws.join(".team/logs")).unwrap();
            fs::write(f.root.join(audit), prefix).unwrap();
            if !refused {
                let before = f.inputs();
                let (rc, out, _) = f.cli(&["status", "amber", "--json", "--team", "alpha"]);
                assert_eq!(rc, 0);
                let v: Value = serde_json::from_str(&out).unwrap();
                assert_eq!(v["nodes"][0]["runtime_status"], "running");
                assert_eq!(v["nodes"][0]["health"], "unknown");
                assert_tree(&before, &f.inputs());
            }
            let before = f.inputs();
            let mut c = f.cmd(BIN);
            c.args([server, "--workspace"]).arg(&f.ws);
            if tag == "alias" {
                c.env("TEAM_AGENT_OWNER_TEAM_ID", "first-name");
            }
            let (rc, out, err) = f.run(c, RPC);
            let parsed: Value = serde_json::from_str(&out).unwrap();
            assert_eq!(parsed["id"], 17);
            let out = if refused {
                out
            } else {
                let carrier =
                    format!(r#", \"pane_pid\": {pid}, \"pane_birth_identity\": \"{birth}\""#);
                assert_eq!(out.matches(&carrier).count(), 1, "{out}");
                let occupant = format!(
                    r#", \"pi_occupant\": {{\"pid\": {pid}, \"birth\": \"{birth}\"}}"#
                );
                out.replace(&carrier, "").replace(&occupant, "")
            };
            golden(&format!("rpc_{tag}"), json!([rc, out, err]));
            let mut after = f.inputs();
            let (_, new) = after.get_mut(audit).expect("MCP audit removed");
            let suffix = new
                .strip_prefix(prefix.as_slice())
                .expect("audit prefix overwritten");
            let mut events: Vec<Value> = std::str::from_utf8(suffix)
                .unwrap()
                .lines()
                .map(|s| serde_json::from_str(s).unwrap())
                .collect();
            if server == "mcp-server" {
                assert!(events.len() >= 2);
                let exit = events.pop().unwrap();
                let start = events.remove(0);
                let birth = start["birth_identity"].as_str().unwrap();
                let parts: Vec<_> = birth.split(':').collect();
                assert_eq!(parts.len(), 3);
                assert_eq!(parts[0], std::env::consts::OS);
                if cfg!(target_os = "macos") {
                    assert!(parts[1].parse::<u64>().unwrap() > 0);
                    assert!(parts[2].parse::<u64>().unwrap() < 1_000_000);
                } else {
                    assert_eq!(parts[1].len(), 36);
                    assert!(parts[1].chars().all(|c| c.is_ascii_hexdigit() || c == '-'));
                    assert!(parts[2].parse::<u64>().unwrap() > 0);
                }
                let pid: u32 = fs::read_to_string(f.ctl.join("last_pid"))
                    .unwrap()
                    .parse()
                    .unwrap();
                for (mut ev, kind, reason) in [
                    (start.clone(), "mcp.server_started", None),
                    (exit, "mcp.server_exit", Some("stdin_eof")),
                ] {
                    timestamp(&mut ev, "/ts");
                    let mut expected = json!({"agent_id":(!refused).then_some("amber"),"birth_identity":birth,"error":null,"event":kind,"owner_team_id":(!refused).then_some("alpha"),"pid":pid,"ppid":std::process::id(),"reason":reason,"ts":"<RFC3339>","workspace":f.ws});
                    if refused && kind == "mcp.server_started" {
                        // An unbound start names why no seat was captured: the recorded
                        // ancestor belongs to another team, or no record names a process.
                        expected["hint"] = json!(if tag == "wrong" {
                            "caller conflicts with a team record or could not be verified; the next call checks again"
                        } else {
                            "no team record belongs to this process"
                        });
                    }
                    assert_eq!(ev, expected);
                }
            }
            if refused {
                assert_eq!(events.len(), 1);
                timestamp(&mut events[0], "/ts");
                golden(&format!("audit_{tag}"), events.remove(0));
            } else {
                assert!(events.is_empty());
                assert!(!out.contains("sibling_only"));
                let body: Value =
                    serde_json::from_str(parsed["result"]["content"][0]["text"].as_str().unwrap())
                        .unwrap();
                assert_eq!(body["ready"], false);
                assert_eq!(body["agents"]["amber"]["status"], "running");
                assert_eq!(body["not_ready"]["reasons"], json!(["leader_receiver_unbound"]));
            }
            *new = prefix.to_vec();
            assert_tree(&before, &after);
        }
    }
}

#[test]
fn doctor_links_and_orphan_dry_run() {
    let f = Fixture::new();
    // A ps table gets a fixed 500 ms; tmux gets the remaining Duration.
    // Classify only a reported probe deadline, never retry or accept it.
    let timeout = regex::Regex::new(
        r"(?:^|: )(?:ps exceeded 500ms timeout|tmux exceeded [0-9]+(?:\.[0-9]+)?(?:ms|µs|ns) timeout|host latency exceeds 500ms|host unreachable: timed out|native_observation_timeout)$",
    ).unwrap();
    for (tag, extra, seat_state) in [
        ("doctor_shell", vec!["--team", "alpha"], "S"),
        ("doctor_t", vec!["--team", "alpha"], "T"),
        ("doctor_z", vec!["--team", "alpha"], "Z"),
        ("doctor_unknown", vec!["--team", "not-a-team"], "S"),
        ("orphans", vec!["--gate", "orphans"], "S"),
        ("orphan_scan_failure", vec!["--gate", "orphans"], "S"),
    ] {
        let before = f.inputs();
        let mut c = f.cmd(BIN);
        c.arg("doctor")
            .args(extra)
            .args(["--json", "--workspace"])
            .arg(&f.ws)
            .env("SEAT_STATE", seat_state);
        if tag == "orphan_scan_failure" {
            c.env("SCAN_FAIL", "1");
        }
        let (rc, out, err) = f.run(c, "");
        let out = if out.contains(f.ws.to_str().unwrap()) {
            token(&out, f.ws.to_str().unwrap(), "<WS>")
        } else {
            out
        };
        let mut v: Value = serde_json::from_str(&out).unwrap();
        for link in v["links"].as_array().into_iter().flatten() {
            if let Some(message) = link["message"].as_str().filter(|m| timeout.is_match(m)) {
                panic!("B0 doctor 500 ms budget exceeded under host load (not a product verdict): {message}");
            }
        }
        if tag.starts_with("orphan") {
            timestamp(&mut v, "/scanned_at");
        } else {
            assert_eq!(
                v["binary_reference"],
                fs::canonicalize(BIN).unwrap().to_str().unwrap()
            );
            v["binary_reference"] = json!("<BIN>");
        }
        golden(tag, json!([rc, v, err]));
        let mut expected = before;
        if tag == "doctor_shell" {
            input_lock(&mut expected);
        }
        assert_tree(&expected, &f.inputs());
    }
    assert!(!f
        .logs("tmux.log")
        .iter()
        .any(|x| x.contains("send-keys") || x.contains("kill-session")));
}

#[test]
fn only_validated_status_retires_legacy() {
    let f = Fixture::new();
    use std::os::unix::process::CommandExt;
    let mut cmd = f.cmd("/bin/sh");
    cmd.arg0("team-agent")
        .args([
            "-c",
            "printf 'T8_READY\\n'; read -r response",
            "coordinator",
            "--workspace",
        ])
        .arg(&f.ws)
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut owned = proc_guard::FixtureGroup::spawn(&mut cmd, &f.ws, Duration::from_secs(19));
    let pid = owned.id(); // The child announces readiness and blocks on its owned stdin.
    let pipe = owned.stdout.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        use std::io::BufRead;
        let mut s = String::new();
        std::io::BufReader::new(pipe).read_line(&mut s).unwrap();
        let _ = tx.send(s);
    });
    let ack = rx
        .recv_timeout(WAIT)
        .expect("coordinator fixture readiness deadline");
    assert_eq!(ack, "T8_READY\n");
    reader.join().unwrap();
    let rt = f.ws.join(".team/runtime");
    fs::write(rt.join("coordinator.pid"), pid.to_string()).unwrap();
    fs::write(rt.join("coordinator.json"),json!({"pid":pid,"source":"start","protocol_version":1,"message_store_schema_version":5,"updated_at":"2025-01-01T00:00:00Z"}).to_string()).unwrap();
    let mut expected = f.inputs();
    for args in [
        vec!["doctor", "--team", "alpha", "--json"],
        vec!["status", "missing", "--json"],
        vec!["status", "--json"],
    ] {
        let mut c = f.cmd(BIN);
        c.args(&args)
            .arg("--workspace")
            .arg(&f.ws)
            .env("OWN_PID", pid.to_string())
            .env("SEAT_STATE", "T");
        let (rc, out, err) = f.run(c, "");
        if args == ["status", "--json"] {
            assert_eq!(rc, 0, "{out} {err}");
            for name in ["coordinator.pid", "coordinator.json"] {
                assert!(expected
                    .remove(&Path::new("ws/.team/runtime").join(name))
                    .is_some());
            }
            let status = owned
                .try_wait()
                .unwrap()
                .expect("verified legacy writer not retired by status");
            assert_eq!(status.signal(), Some(15));
        } else {
            assert!(owned.try_wait().unwrap().is_none());
        }
        let observed = f.inputs();
        if args == ["status", "--json"] {
            accept_retire_audit(&mut expected, &observed, &f.ws, pid);
        }
        if args[0] == "doctor" && observed != expected {
            // L5 can reach the input exercise if L3 lacked a process table.
            input_lock(&mut expected);
        }
        assert_tree(&expected, &observed);
    }
    fs::write(rt.join("coordinator.pid"), "invalid-pid").unwrap();
    fs::write(rt.join("coordinator.json"), "{}").unwrap();
    let stale = f.inputs();
    assert_eq!(f.cli(&["status", "--json"]).0, 0);
    assert_tree(&stale, &f.inputs());
}
