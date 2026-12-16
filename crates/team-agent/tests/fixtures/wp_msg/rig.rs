//! Subprocess-only send fixture. Child environments never inherit seat or tmux identity.
#![allow(dead_code)] // G and R share the rig, not every adapter.
use serde_json::{Value, json};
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
        if !self.pane.is_empty() {
            agents.insert(
                "r1".into(),
                json!({"status":"running","pane_id":self.pane,"dialect":"enter"}),
            );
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
    fn command(&self, exe: &Path, w: &Path) -> Command {
        let paths = env::var_os("PATH").unwrap();
        let path =
            env::join_paths(std::iter::once(self.root.join("bin")).chain(env::split_paths(&paths)))
                .unwrap();
        let mut c = Command::new(exe);
        c.env_clear()
            .env("PATH", path)
            .env("HOME", self.root.join("home"))
            .env("TMUX_TMPDIR", self.root.join("sock"))
            .env("TEAM_AGENT_TEST_TMP", self.root.join("tmp"))
            .env("TMPDIR", self.root.join("tmp"))
            .env("TERM", "xterm")
            .env("WP_ROOT", &self.root)
            .env("WP_SOCKET", self.root.join("s"))
            .current_dir(w);
        c
    }
    pub fn live(&mut self) {
        let real = env::split_paths(&env::var_os("PATH").unwrap())
            .map(|p| p.join("tmux"))
            .find(|p| p.is_file())
            .unwrap();
        std::os::unix::fs::symlink(real, self.root.join("real-tmux")).unwrap();
        self.shim("tmux", "#!/bin/sh\n[ \"$1\" = -S ] && [ \"$2\" = \"$WP_SOCKET\" ] || exit 90\ncase \"$3\" in paste-buffer|send-keys) printf '%s\\n' \"$3\" >> \"$WP_ROOT/actuator\";; esac\nexec \"$WP_ROOT/real-tmux\" \"$@\"\n");
        let o = self
            .command(Path::new("tmux"), &self.w)
            .arg("-S")
            .arg(self.root.join("s"))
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
        self.workspace("w0");
    }
    pub fn trace(&self) -> Vec<u8> {
        match fs::read(self.root.join("actuator")) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => vec![],
            Err(e) => panic!("{e}"),
        }
    }
    pub fn cli(&self, w: &Path, args: &[&str]) -> Output {
        self.command(Path::new(env!("CARGO_BIN_EXE_team-agent")), w)
            .args(args)
            .args(["--team", "alpha", "--json", "--workspace"])
            .arg(w)
            .output()
            .unwrap()
    }
    pub fn mcp(&self, w: &Path, request: &Value) -> Output {
        let mut p = self
            .command(Path::new(env!("CARGO_BIN_EXE_team-agent")), w)
            .args(["mcp-tool-once", "--workspace"])
            .arg(w)
            .env("TEAM_AGENT_ID", "src")
            .env("TEAM_AGENT_OWNER_TEAM_ID", "alpha")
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
            let _ = self
                .command(Path::new("tmux"), &self.root)
                .arg("-S")
                .arg(self.root.join("s"))
                .arg("kill-server")
                .output();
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
