//! Subprocess-only send fixture. Child environments never inherit seat or tmux identity.
#![allow(dead_code)] // G and R share the rig, not every adapter.
#[path = "../../support/hermetic.rs"]
mod hermetic;
use hermetic::HermeticTestEnv;
use serde_json::{json, Value};
use std::{
    env, fs,
    io::Write,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
};

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Adapter {
    Cli,
    Mcp,
}

pub struct Rig {
    pub root: PathBuf,
    pub w: PathBuf,
    pub pane: String,
    operator: Option<String>,
    src: Option<String>,
}
impl Rig {
    pub fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = env::temp_dir().join(format!(
            "m{:x}.{:x}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        let root = root.canonicalize().unwrap();
        for dir in ["home", "sock", "tmp", "bin"] {
            fs::create_dir(root.join(dir)).unwrap();
        }
        let rig = Self {
            w: root.join("w0"),
            root,
            pane: String::new(),
            operator: None,
            src: None,
        };
        rig.workspace("w0");
        rig.shim("tmux", "#!/bin/sh\ncase \" $* \" in *' paste-buffer '*|*' send-keys '*) printf '%s\\n' \"$*\" >> \"$WP_ROOT/actuator\";; esac\nexit 1\n");
        rig
    }
    pub fn workspace(&self, name: &str) -> PathBuf {
        let w = self.root.join(name);
        fs::create_dir_all(w.join(".team/runtime")).unwrap();
        let mut agents = serde_json::Map::new();
        for id in ["off", "r1", "r2", "src"] {
            agents.insert(id.into(), json!({"status":"stopped"}));
        }

        let state = json!({"active_team_key":"alpha","teams":{"alpha":{"team_id":"alpha","status":"stopped","tmux_socket":self.root.join("s"),"agents":agents}}});
        fs::write(
            w.join(".team/runtime/state.json"),
            serde_json::to_vec(&state).unwrap(),
        )
        .unwrap();
        w
    }
    pub fn shim(&self, name: &str, source: &str) {
        let p = self.root.join("bin").join(name);
        fs::write(&p, source).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o700)).unwrap();
    }
    fn configure(&self, c: &mut Command, w: &Path) {
        let paths = env::var_os("PATH").unwrap();
        let path =
            env::join_paths(std::iter::once(self.root.join("bin")).chain(env::split_paths(&paths)))
                .unwrap();
        c.env("PATH", path)
            .env("HOME", self.root.join("home"))
            .env("TMUX_TMPDIR", self.root.join("sock"))
            .env("TEAM_AGENT_TEST_TMP", self.root.join("tmp"))
            .env("TMPDIR", self.root.join("tmp"))
            .env("TERM", "xterm")
            .env("WP_ROOT", &self.root)
            .env("WP_SOCKET", self.root.join("s"))
            .current_dir(w);
    }
    fn tmux(&self) -> Command {
        let mut c = Command::new("tmux");
        c.env_clear().arg("-S").arg(self.root.join("s"));
        self.configure(&mut c, &self.w);
        c
    }
    fn start_caller(&self, name: &str) -> String {
        HermeticTestEnv::start_driver(
            self.tmux()
                .args(["-f", "/dev/null", "new-session", "-d", "-s", name]),
            &self.root.join(name),
            env!("CARGO_BIN_EXE_team-agent"),
        )
    }
    fn publish(&self, seat: &str, pane: &str, mut row: Value) {
        let info = self
            .tmux()
            .args(["display-message", "-p", "-t", pane, "#{pane_pid}"])
            .output()
            .unwrap();
        assert!(info.status.success(), "{info:?}");
        let pid: u32 = String::from_utf8(info.stdout)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let birth = team_agent_contract::host::process::process_birth_identity(pid)
            .expect("live pane carrier");
        let path = self.w.join(".team/runtime/state.json");
        let mut state: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        row["status"] = json!("running");
        row["owner_team_id"] = json!("alpha");
        row["pane_id"] = json!(pane);
        row["pane_pid"] = json!(pid);
        row["pane_birth_identity"] = json!(birth);
        state["teams"]["alpha"]["agents"][seat] = row;
        fs::write(path, serde_json::to_vec(&state).unwrap()).unwrap();
    }
    // The operator stays unbound. Only the separate MCP pane owns alpha/src.
    pub fn receipts(adapter: Adapter) -> Self {
        let mut rig = Self::new();
        std::os::unix::fs::symlink(hermetic::fixture_tmux_binary(), rig.root.join("real-tmux"))
            .unwrap();
        rig.shim(
            "tmux",
            r#"#!/bin/sh
case " $* " in *' paste-buffer '*|*' send-keys '*) printf '%s\n' "$3" >> "$WP_ROOT/actuator";; esac
[ "$1" = -S ] && [ "$2" = "$WP_SOCKET" ] || exit 90
exec "$WP_ROOT/real-tmux" "$@"
"#,
        );
        rig.operator = Some(rig.start_caller("operator"));
        if adapter == Adapter::Mcp {
            let src = rig.start_caller("src");
            assert_ne!(rig.operator.as_ref(), Some(&src));
            rig.publish("src", &src, json!({"provider":"fake"}));
            rig.src = Some(src);
        }
        rig
    }
    pub fn live(&mut self) {
        let o = self
            .tmux()
            .args([
                "-f",
                "/dev/null",
                "new-session",
                "-d",
                "-P",
                "-F",
                "#{pane_id}",
                "-s",
                "receipt",
                "exec sleep 25",
            ])
            .output()
            .unwrap();
        assert!(
            o.status.success(),
            "tmux setup: {}",
            String::from_utf8_lossy(&o.stderr)
        );
        self.pane = String::from_utf8(o.stdout).unwrap().trim().to_string();
        assert!(self.pane.starts_with('%'));
        self.publish("r1", &self.pane, json!({"dialect":"enter"}));
    }
    pub fn trace(&self) -> Vec<u8> {
        match fs::read(self.root.join("actuator")) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => vec![],
            Err(e) => panic!("{e}"),
        }
    }
    fn caller(&self, name: &str, pane: &str, w: &Path, args: &[&str]) -> Command {
        let mut c = HermeticTestEnv::driver_client(&self.root.join(name), args, w);
        self.configure(&mut c, w);
        c.env("TMUX", format!("{},0,0", self.root.join("s").display()))
            .env("TMUX_PANE", pane);
        c
    }
    pub fn cli(&self, w: &Path, args: &[&str]) -> Output {
        let mut args = args.to_vec();
        args.extend(["--team", "alpha", "--json"]);
        if let Some(pane) = &self.operator {
            return self.caller("operator", pane, w, &args).output().unwrap();
        }
        // The coordinator retirement probe runs without a terminal.
        let mut c = Command::new(env!("CARGO_BIN_EXE_team-agent"));
        c.env_clear();
        self.configure(&mut c, w);
        c.args(args).arg("--workspace").arg(w).output().unwrap()
    }
    pub fn mcp(&self, w: &Path, request: &Value) -> Output {
        let mut p = self
            .caller("src", self.src.as_ref().unwrap(), w, &["mcp-tool-once"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        writeln!(p.stdin.take().unwrap(), "{request}").unwrap();
        p.wait_with_output().unwrap()
    }
    pub fn send(
        &self,
        adapter: Adapter,
        to: &str,
        body: &str,
        mailbox: bool,
        id: Option<&str>,
        refused: bool,
    ) -> Value {
        if adapter == Adapter::Cli {
            let mut args = vec!["send", "--detail", "--targets", to, body];
            if mailbox {
                args.push("--mailbox");
            }
            if let Some(id) = id {
                args.extend(["--message-id", id]);
            }
            return payload(self.cli(&self.w, &args), i32::from(refused));
        }
        assert!(id.is_none());
        let params =
            json!({"name":"send_message","arguments":{"to":to,"content":body,"mailbox":mailbox}});
        let rpc = payload(
            self.mcp(
                &self.w,
                &json!({"jsonrpc":"2.0","id":17,"method":"tools/call","params":params}),
            ),
            0,
        );
        assert_eq!(rpc["id"], 17);
        assert!(rpc.get("error").is_none());
        assert_eq!(rpc["result"]["isError"], refused, "{rpc}");
        serde_json::from_str(rpc["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
    }
    pub fn messages(&self, w: &Path, who: &str) -> Vec<Value> {
        let inbox = payload(self.cli(w, &["inbox", who, "-n", "100"]), 0);
        assert_eq!(inbox["recipient"], who);
        assert!(
            inbox.get("malformed_records").is_none() || inbox["malformed_records"] == 0,
            "{inbox}"
        );
        inbox["messages"].as_array().unwrap().clone()
    }
}
impl Drop for Rig {
    fn drop(&mut self) {
        if self.root.join("s").exists() {
            let _ = self.tmux().arg("kill-server").output();
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}
pub fn payload(o: Output, code: i32) -> Value {
    assert_eq!(
        o.status.code(),
        Some(code),
        "{}\n{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    );
    serde_json::from_slice(&o.stdout).unwrap()
}
