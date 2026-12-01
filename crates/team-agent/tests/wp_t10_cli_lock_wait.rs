use serde_json::{json, Value};
use std::fs::{self, File, OpenOptions};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use team_agent::provider::argv_route::{mutate, Mutation};

const PROMPT: &str = "leader-prompt.txt";
const ROUTE: &str = "argv-routing.json";
const PROMPT_LOCK: &str = "leader-prompt.lock";
const ROUTE_LOCK: &str = "argv-routing.lock";
const ENABLE: &[&str] = &["route", "enable", "--json"];
const HOLD: Duration = Duration::from_millis(1500);
static NEXT: AtomicU64 = AtomicU64::new(0);

struct Fixture {
    root: PathBuf,
    home: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        // Unlike the shared TempWorkspace helper, stay within the runner's TMPDIR on macOS.
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("t10-{}-{id}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let f = Self {
            home: root.join("h"),
            root,
        };
        for name in ["h", "tmp", "tmux", "test"] {
            fs::create_dir(f.root.join(name)).unwrap();
        }
        f
    }

    fn path(&self, name: &str) -> PathBuf {
        self.home.join(".team-agent").join(name)
    }

    fn spawn(&self, args: &[&str]) -> Running {
        let stdout = self
            .root
            .join(format!("out-{}", NEXT.fetch_add(1, Ordering::Relaxed)));
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_team-agent"));
        cmd.args(args)
            .env_clear()
            .env("HOME", &self.home)
            .env("TMPDIR", self.root.join("tmp"))
            .env("TMUX_TMPDIR", self.root.join("tmux"))
            .env("TEAM_AGENT_TEST_TMP", self.root.join("test"))
            .env("PATH", "/usr/bin:/bin")
            .current_dir(&self.root)
            .stdin(Stdio::null())
            .stdout(File::create(&stdout).unwrap());
        let start = Instant::now();
        Running {
            child: cmd.spawn().unwrap(),
            start,
            stdout,
        }
    }

    fn hold(&self, name: &str) -> File {
        fs::create_dir_all(self.home.join(".team-agent")).unwrap();
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.path(name))
            .unwrap();
        lock.try_lock().expect("private fixture lock starts free");
        lock
    }

    fn timed_out(&self, lock: &str, args: &[&str], reason: &str, config: &str) {
        let held = self.hold(lock);
        let (report, elapsed) = self.spawn(args).finish(false);
        assert_eq!(report["reason"], reason, "{report}");
        assert_eq!(report["config_path"], json!(self.path(config)));
        assert!(
            (Duration::from_millis(4800)..=Duration::from_secs(9)).contains(&elapsed),
            "{reason}: expected 4.8–9 s, got {elapsed:?}"
        );
        held.unlock().unwrap();
    }

    fn retry(&self, args: &[&str]) {
        let (_, elapsed) = self.spawn(args).finish(true);
        assert!(
            elapsed < Duration::from_secs(4),
            "uncontended retry: {elapsed:?}"
        );
    }

    fn release_while_waiting(&self, lock: &str, args: &[&str]) {
        let held = self.hold(lock);
        let mut waiting = self.spawn(args);
        // The bounded hold is the timing input: the same child must survive contention.
        std::thread::sleep(HOLD);
        assert!(
            waiting.child.try_wait().unwrap().is_none(),
            "completed with {lock} still held"
        );
        held.unlock().unwrap();
        let (_, elapsed) = waiting.finish(true);
        assert!(
            (HOLD..=Duration::from_millis(4500)).contains(&elapsed),
            "wait then acquire {lock}: {elapsed:?}"
        );
    }

    fn route_enabled(&self) -> Value {
        let config: Value = serde_json::from_slice(&fs::read(self.path(ROUTE)).unwrap()).unwrap();
        config["enabled"].clone()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

struct Running {
    child: Child,
    start: Instant,
    stdout: PathBuf,
}

impl Running {
    fn finish(mut self, success: bool) -> (Value, Duration) {
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                let elapsed = self.start.elapsed();
                let output = fs::read_to_string(&self.stdout).unwrap();
                assert_eq!(status.success(), success, "status {status}: {output}");
                return (
                    serde_json::from_str(&output).expect("one CLI JSON report"),
                    elapsed,
                );
            }
            assert!(
                self.start.elapsed() < Duration::from_secs(12),
                "child fixture deadline (12 s) exceeded; terminating CLI"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if !matches!(self.child.try_wait(), Ok(Some(_))) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn absent(path: &Path) {
    assert_eq!(
        fs::symlink_metadata(path).unwrap_err().kind(),
        ErrorKind::NotFound,
        "{path:?}"
    );
}

#[test]
fn g1_concurrent_appends_preserve_both_updates() {
    let f = Fixture::new();
    f.spawn(&["leader-prompt", "set", "--json", "--", "base"])
        .finish(true);
    let held = f.hold(PROMPT_LOCK);
    let left = f.spawn(&["leader-prompt", "append", "--json", "--", "left"]);
    let right = f.spawn(&["leader-prompt", "append", "--json", "--", "right"]);
    held.unlock().unwrap();
    left.finish(true);
    right.finish(true);
    let (shown, _) = f.spawn(&["leader-prompt", "show", "--json"]).finish(true);
    let body = shown["prompt"].as_str().unwrap();
    assert!(
        matches!(body, "base\n\nleft\n\nright" | "base\n\nright\n\nleft"),
        "{body:?}"
    );
}

#[test]
fn g2_clear_missing_creates_no_lock_apparatus() {
    let f = Fixture::new();
    let (report, _) = f.spawn(&["leader-prompt", "clear", "--json"]).finish(true);
    assert_eq!(report["configured"], false);
    absent(&f.path(PROMPT_LOCK));
    absent(&f.path(PROMPT));
    absent(&f.home.join(".team-agent"));
}

#[test]
fn g3_unwritable_parents_report_exact_paths() {
    let mut f = Fixture::new();
    let set = &["leader-prompt", "set", "--json", "--", "x"];
    fs::write(f.home.join(".team-agent"), b"not a directory").unwrap();
    let (error, _) = f.spawn(set).finish(false);
    assert_eq!(error["reason"], "leader_prompt_write_failed");
    assert_eq!(error["config_path"], json!(f.path(PROMPT)));
    #[cfg(unix)]
    assert_eq!(error["io_path"], json!(f.path(PROMPT)));

    f.home = f.root.join("missing-home");
    let (error, _) = f.spawn(set).finish(false);
    assert_eq!(error["reason"], "leader_prompt_write_failed");
    assert_eq!(error["config_path"], json!(f.path(PROMPT)));
    assert_eq!(error["io_path"], json!(f.home.join(".team-agent")));
    absent(&f.home);
    let (mut route, _) = f.spawn(ENABLE).finish(false);
    for key in ["error", "action"] {
        let text = route.as_object_mut().unwrap().remove(key).unwrap();
        assert!(
            text.as_str().is_some_and(|s| !s.is_empty()),
            "missing {key} text"
        );
    }
    assert_eq!(
        route,
        json!({"ok":false, "reason":"argv_route_config_unreadable",
        "config_path":f.path(ROUTE), "operation":"enable", "persisted_enabled":null,
        "effective_enabled":false, "enabled_source":"default", "override_status":"unset"})
    );
    absent(&f.home);
}

#[test]
fn g4_route_timeout_and_acquire_after_release() {
    let f = Fixture::new();
    f.timed_out(ROUTE_LOCK, ENABLE, "argv_route_lock_timeout", ROUTE);
    absent(&f.path(ROUTE));
    f.retry(ENABLE);
    assert_eq!(f.route_enabled(), true);
    f.release_while_waiting(ROUTE_LOCK, &["route", "disable", "--json"]);
    assert_eq!(f.route_enabled(), false);
}

#[test]
fn g5_route_unlocks_between_in_process_writes() {
    let f = Fixture::new();
    let path = f.path(ROUTE);
    for enabled in [true, false] {
        let (config, present) = mutate(&path, Mutation::Enable(enabled)).unwrap();
        assert!(present);
        assert_eq!(config.enabled, enabled);
        assert_eq!(f.route_enabled(), enabled);
    }
}

#[cfg(unix)]
#[test]
fn g6_prompt_rejects_symlinked_lock_but_route_accepts_it() {
    use std::os::unix::fs::symlink;
    let f = Fixture::new();
    fs::create_dir(f.home.join(".team-agent")).unwrap();
    let target = f.root.join("ordinary-file");
    fs::write(&target, b"sentinel").unwrap();
    for name in [PROMPT_LOCK, ROUTE_LOCK] {
        symlink(&target, f.path(name)).unwrap();
    }
    let (error, _) = f
        .spawn(&["leader-prompt", "set", "--json", "--", "text"])
        .finish(false);
    assert_eq!(error["reason"], "leader_prompt_write_failed");
    assert_eq!(error["config_path"], json!(f.path(PROMPT)));
    assert_eq!(error["io_path"], json!(f.path(PROMPT_LOCK)));
    absent(&f.path(PROMPT));
    f.spawn(ENABLE).finish(true);
    assert_eq!(f.route_enabled(), true);
    assert_eq!(fs::read(&target).unwrap(), b"sentinel");
}

#[test]
fn g7_prompt_timeout_and_acquire_after_release() {
    let f = Fixture::new();
    let set = |text| ["leader-prompt", "set", "--json", "--", text];
    f.spawn(&set("seed")).finish(true);
    f.timed_out(
        PROMPT_LOCK,
        &set("replacement"),
        "leader_prompt_lock_timeout",
        PROMPT,
    );
    assert_eq!(fs::read_to_string(f.path(PROMPT)).unwrap(), "seed");
    f.retry(&set("replacement"));
    assert_eq!(fs::read_to_string(f.path(PROMPT)).unwrap(), "replacement");
    f.release_while_waiting(PROMPT_LOCK, &set("waited"));
    assert_eq!(fs::read_to_string(f.path(PROMPT)).unwrap(), "waited");
}
