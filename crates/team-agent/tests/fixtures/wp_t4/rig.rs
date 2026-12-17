//! Real, private tmux and disk fixtures shared by the two t4 integration binaries.
#![allow(dead_code)] // Each binary uses a different subset of these fixture operations.

#[path = "../../support/hermetic.rs"]
mod terminal;
use serde_json::{json, Value};
use std::{
    env, fs,
    io::{Read, Write},
    os::{
        fd::AsRawFd,
        unix::{fs::PermissionsExt, process::CommandExt},
    },
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    sync::atomic::{AtomicU32, Ordering},
    time::{Duration, Instant},
};

const SHIM: &str = r#"#!/bin/sh
set -eu
original() { exec "$REAL_TMUX" "$@"; }
gate() {
    test -n "${GATE:-}" || return 0
    if mkdir "$GATE/fired" 2>/dev/null; then
        printf x >> "$GATE/hits"
        printf x > "$GATE/arrived"
        read -r go < "$GATE/release"
        test "$go" = go
    fi
}
check() {
    case "${1:-}" in -S|-L) shift 2;; esac
    case "${ARM:-}:${1:-}:${2:-}" in
        list:list-panes:-a|stop:kill-session:*) gate;;
        nonce:set-option:-p) if test "${3:-}" = -o && test "${6:-}" = @team_agent_pane_binding_nonce; then gate; fi;;
    esac
}
check "$@"
original "$@"
"#;
static NEXT: AtomicU32 = AtomicU32::new(0);

pub struct Rig {
    pub root: PathBuf,
    pub ws: PathBuf,
    socket: PathBuf,
    real: PathBuf,
    path: std::ffi::OsString,
}
impl Rig {
    pub fn new() -> Self {
        let root = fs::canonicalize(env::temp_dir()).unwrap().join(format!(
            "t4-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        for name in ["bin", "w/.team/runtime", "home", "tm", "tmp"] {
            fs::create_dir_all(root.join(name)).unwrap();
        }
        let dirs: Vec<_> = env::split_paths(&env::var_os("PATH").unwrap()).collect();
        let executable = |name: &str| {
            dirs.iter()
                .map(|d| d.join(name))
                .find(|p| p.is_file())
                .unwrap()
        };
        let real = executable("tmux").canonicalize().unwrap();
        let socket = root.join("s");
        assert!(
            socket.as_os_str().len() < 103,
            "runner TMPDIR too long for a tmux socket"
        );
        let path =
            env::join_paths(std::iter::once(root.join("bin")).chain(dirs.iter().cloned())).unwrap();
        let rig = Self {
            ws: root.join("w"),
            root,
            socket,
            real,
            path,
        };
        let script = rig.root.join("bin/tmux");
        fs::write(&script, SHIM).unwrap();
        fs::set_permissions(script, fs::Permissions::from_mode(0o755)).unwrap();

        rig.open_pane(true, "one");
        rig
    }
    fn command(&self, bin: &Path) -> Command {
        let mut c = Command::new(bin);
        c.env_clear()
            .current_dir(&self.ws)
            .env("PATH", &self.path)
            .env("REAL_TMUX", &self.real)
            .env("HOME", self.root.join("home"))
            .env("TMPDIR", self.root.join("tmp"))
            .env("TEAM_AGENT_TEST_TMP", self.root.join("tmp"))
            .env("TEAM_AGENT_AGENDA_RUNTIME_DIR", self.root.join("agenda"))
            .env("TMUX_TMPDIR", self.root.join("tm"))
            .env("TERM", "xterm")
            .env("SHELL", "/bin/sh")
            .env("LC_ALL", "C")
            .env("USER", "oracle");
        c
    }
    pub fn tmux(&self, args: &[&str]) -> String {
        let o = self
            .command(&self.real)
            .args(["-f", "/dev/null", "-S"])
            .arg(&self.socket)
            .args(args)
            .output()
            .unwrap();
        assert!(
            o.status.success(),
            "tmux {args:?}: {}",
            String::from_utf8_lossy(&o.stderr)
        );
        String::from_utf8(o.stdout).unwrap().trim_end().to_owned()
    }
    pub fn open_pane(&self, first: bool, name: &str) -> String {
        let target = if first {
            ["new-session", "-s", "claim"]
        } else {
            ["new-window", "-t", "claim:"]
        };
        let id = self.tmux(
            &[
                &target[..],
                &[
                    "-d",
                    "-n",
                    name,
                    "-P",
                    "-F",
                    "#{pane_id}",
                    "-c",
                    self.ws.to_str().unwrap(),
                    "python3",
                    "-I",
                    "-c",
                    terminal::HermeticTestEnv::PANE_DRIVER,
                    self.root.join("{pane}.sock").to_str().unwrap(),
                ],
            ]
            .concat(),
        );
        let deadline = Instant::now() + Duration::from_secs(12);
        while !self.root.join(format!("{id}.sock")).exists() {
            assert!(Instant::now() < deadline, "provider fixture not ready");
            std::thread::sleep(Duration::from_millis(20));
        }
        id
    }
    pub fn seed(&self, shape: &str) {
        let a = json!({"team_key":"a", "active_team_key":"a", "session_name":"claim", "team_depth":0, "agents":{}, "tasks":[]});
        let mut b = json!({"team_key":"b", "active_team_key":"b", "session_name":"other", "team_dir":null, "team_depth":1, "agents":{}, "tasks":[], "extension":{"only_b":"retain"}});
        let doc = match shape {
            "single" => a,
            "canonical" | "migration" => {
                if shape == "migration" {
                    b["leader_receiver"] =
                        json!({"provider":"fake","pane_id":"%88","owner_epoch":7});
                }
                let mut d = a.clone();
                d["teams"] = json!({"a":a,"b":b});
                d
            }
            "legacy" => {
                b["teams"] = json!({"a":a});
                b
            }
            _ => panic!("unknown fixture {shape}"),
        };
        fs::write(self.state_path(), serde_json::to_vec_pretty(&doc).unwrap()).unwrap();
    }
    pub fn state_path(&self) -> PathBuf {
        self.ws.join(".team").join("runtime").join("state.json")
    }
    pub fn state(&self) -> Value {
        serde_json::from_slice(&fs::read(self.state_path()).unwrap()).unwrap()
    }
    pub fn team_cmd(&self, pane: &str, verb: &str) -> Command {
        let mut c = self.command(Path::new("python3"));
        // The relay is not a worker or the CLI: keep CLI arguments and its
        // working directory on the pane side of the boundary.
        c.current_dir(&self.root);
        c.args(["-I", "-c", terminal::HermeticTestEnv::PANE_CLIENT])
            .arg(self.root.join(format!("{pane}.sock")))
            .env("PANE_TEST_CWD", &self.ws)
            .env(
                "PANE_TEST_ARGV",
                json!([
                    env!("CARGO_BIN_EXE_team-agent"),
                    verb,
                    "--workspace",
                    self.ws,
                    "--team",
                    "a",
                    "--json"
                ])
                .to_string(),
            )
            .env("TMUX_PANE", pane)
            .env("TMUX", format!("{},1,0", self.socket.display()));
        c
    }
    pub fn claim_cmd(&self, pane: &str, confirm: bool) -> Command {
        let mut c = self.team_cmd(pane, "claim-leader");
        if confirm {
            c.arg("--confirm");
        }
        c
    }
    pub fn claim(&self, pane: &str, confirm: bool) -> Output {
        self.claim_cmd(pane, confirm).output().unwrap()
    }
    pub fn witness(&self, o: &Output) -> String {
        // Replace known scalar lexemes only. Preserve all original JSON bytes outside them.
        let stream = |b: &[u8]| String::from_utf8(b.to_vec()).unwrap();
        let tty = self.tmux(&["display-message", "-p", "-t", "%0", "#{pane_tty}"]);
        let state = fs::read(self.state_path()).unwrap();
        let events = fs::read(self.ws.join(".team/logs/events.jsonl")).unwrap();
        for line in stream(&events).lines() {
            serde_json::from_str::<Value>(line).unwrap();
        }
        let mut s = format!(
            "exit={}\n[stdout]\n{}[stderr]\n{}[state]\n{}\n[events]\n{}",
            o.status.code().unwrap(),
            stream(&o.stdout),
            stream(&o.stderr),
            stream(&state),
            stream(&events)
        );
        assert!(tty.starts_with("/dev/"));
        s = s.replace(&tty, "<TTY>");
        s = s
            .replace(
                &team_agent::leader::registry::workspace_hash(&self.ws),
                "<WHASH>",
            )
            .replace(self.root.to_str().unwrap(), "<ROOT>");
        success(o);
        let saved = self.state();
        let nonce = saved
            .pointer("/teams/a/leader_receiver/binding_nonce")
            .unwrap()
            .as_str()
            .unwrap();
        assert!(!nonce.is_empty());
        assert_eq!(
            self.tmux(&[
                "show-options",
                "-p",
                "-v",
                "-t",
                "%0",
                "@team_agent_pane_binding_nonce"
            ]),
            nonce
        );
        s = s.replace(&format!("\"{nonce}\""), "\"<NONCE>\"");
        let receiver = &saved["teams"]["a"]["leader_receiver"];
        let pid = self.tmux(&["display-message", "-p", "-t", "%0", "#{pane_pid}"]);
        assert_eq!(receiver["pane_pid"], pid.parse::<u32>().unwrap());
        let birth = receiver["pane_birth_identity"].as_str().unwrap();
        let grammar = if cfg!(target_os = "macos") {
            r"^macos:[1-9][0-9]*:[0-9]+$"
        } else {
            r"^linux:[a-f0-9-]{36}:[1-9][0-9]*$"
        };
        assert!(
            regex::Regex::new(grammar).unwrap().is_match(birth),
            "unexpected owned pane birth identity: {birth}"
        );
        // Only rewrite the A receiver object. Anchor to its serialized by-path identity,
        // so a sibling with matching numbers is neither changed nor masked.
        let pretty = serde_json::to_string_pretty(receiver).unwrap();
        let indent = "      ";
        let needle = format!(
            "\"leader_receiver\": {}",
            pretty.replace('\n', &format!("\n{indent}"))
        );
        assert_eq!(
            stream(&state).matches(&needle).count(),
            1,
            "A receiver must be unambiguous"
        );
        let tokenized = needle
            .replace(&format!("\"pane_pid\": {pid}"), "\"pane_pid\": <PID>")
            .replace(
                &format!("\"pane_birth_identity\": \"{birth}\""),
                "\"pane_birth_identity\": \"<BIRTH>\"",
            );
        // Paths, tty and nonce are already tokenized in the whole-file witness.
        let prior = |x: String| {
            x.replace(&tty, "<TTY>")
                .replace(self.root.to_str().unwrap(), "<ROOT>")
                .replace(&format!("\"{nonce}\""), "\"<NONCE>\"")
        };
        s = s.replace(&prior(needle), &prior(tokenized));
        let uuid = receiver["leader_session_uuid"].as_str().unwrap();
        assert!(regex::Regex::new("^[a-f0-9]{32}$").unwrap().is_match(uuid));
        assert_eq!(
            saved["teams"]["a"]["team_owner"]["leader_session_uuid"],
            uuid
        );
        let driver = self.tmux(&[
            "display-message",
            "-p",
            "-t",
            "%0",
            "#{pane_current_command}",
        ]);
        assert_eq!(receiver["pane_current_command"], driver);
        assert!(driver.to_ascii_lowercase().starts_with("python"));
        s = s
            .replace(
                &format!("\"leader_session_uuid\": \"{uuid}\""),
                "\"leader_session_uuid\": \"<UUID>\"",
            )
            .replace(
                &format!("\"uuid_prefix\": \"{}\"", &uuid[..8]),
                "\"uuid_prefix\": \"<UUID8>\"",
            )
            .replace(
                &format!("\"pane_current_command\": \"{driver}\""),
                "\"pane_current_command\": \"<DRIVER>\"",
            );
        let ts =
            regex::Regex::new(r#"("(?:claimed_at|attached_at|ts)"\s*:\s*)"([^"\n]+)""#).unwrap();
        ts.replace_all(&s, |c: &regex::Captures<'_>| {
            chrono::DateTime::parse_from_rfc3339(&c[2]).unwrap();
            format!("{}\"<TS>\"", &c[1])
        })
        .into_owned()
    }
}
impl Drop for Rig {
    fn drop(&mut self) {
        let _ = self
            .command(&self.real)
            .arg("-S")
            .arg(&self.socket)
            .arg("kill-server")
            .output();
        let _ = fs::remove_dir_all(&self.root);
    }
}

pub fn success(o: &Output) -> Value {
    let msg = String::from_utf8_lossy(&o.stdout);
    assert!(
        o.status.success(),
        "claim failed {:?}: {msg} {}",
        o.status.code(),
        String::from_utf8_lossy(&o.stderr)
    );
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(v["ok"], true, "{msg}");
    assert_eq!(v["status"], "claimed", "{msg}");
    v
}

pub struct Gate {
    dir: PathBuf,
    arrive: fs::File,
    release: fs::File,
    child: Option<Child>,
}
impl Gate {
    pub fn start(rig: &Rig, pane: &str, kind: &str) -> Self {
        Self::arm(rig, pane, kind, rig.claim_cmd(pane, true))
    }
    pub fn reader(rig: &Rig, verb: &str) -> Self {
        Self::arm(rig, verb, "list", rig.team_cmd("%0", verb))
    }
    pub fn stop(rig: &Rig, pane: &str) -> Self {
        Self::arm(rig, pane, "stop", rig.team_cmd(pane, "stop"))
    }
    fn arm(rig: &Rig, pane: &str, kind: &str, mut command: Command) -> Self {
        let dir = rig
            .root
            .join(format!("gate-{}", pane.trim_start_matches('%')));
        fs::create_dir(&dir).unwrap();
        let fifo = |name: &str| {
            let p = dir.join(name);
            assert!(Command::new("mkfifo").arg(&p).status().unwrap().success());
            fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(p)
                .unwrap()
        };
        let arrive = fifo("arrived");
        let release = fifo("release");
        let child = command
            .env("GATE", &dir)
            .env("ARM", kind)
            .process_group(0)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        Self {
            dir,
            arrive,
            release,
            child: Some(child),
        }
    }
    pub fn reached(&mut self) {
        let mut fd = libc::pollfd {
            fd: self.arrive.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: fd is live and the slice passed to poll has exactly one element.
        if unsafe { libc::poll(&mut fd, 1, 4000) } != 1 {
            if self.child.as_mut().unwrap().try_wait().unwrap().is_some() {
                let out = self.child.take().unwrap().wait_with_output().unwrap();
                panic!("command exited before barrier: {out:?}");
            }
            panic!("missing tmux barrier arrival");
        }
        let mut b = [0];
        self.arrive.read_exact(&mut b).unwrap();
        assert_eq!(b, *b"x");
    }
    pub fn finish(mut self) -> Output {
        self.release.write_all(b"go\n").unwrap();
        let o = self.child.take().unwrap().wait_with_output().unwrap();
        assert_eq!(
            fs::read(self.dir.join("hits")).unwrap(),
            b"x",
            "must fire exactly once"
        );
        o
    }
}
impl Drop for Gate {
    fn drop(&mut self) {
        if let Some(mut c) = self.child.take() {
            // Only this unreaped direct child's test-owned process group (including its shim).
            let _ = nix::sys::signal::killpg(
                nix::unistd::Pid::from_raw(c.id() as i32),
                nix::sys::signal::Signal::SIGKILL,
            );
            let _ = c.wait();
        }
    }
}
