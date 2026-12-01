//! Shared CLI byte oracle. Include via `#[path = "fixtures/wp_t7/harness.rs"] mod harness;`.
//! Create a `Sandbox::new()`, seed inputs under `workspace()` if needed, then call
//! `group.check(&sandbox, &["verb", "", "--", "literal"])` once per invocation.
//! `Group::load(path)` reads an ordered JSON array of observations; `group.finish()`
//! rejects unconsumed rows. Reuse a sandbox only for deliberate multi-command journeys.
//! Each row pins argv, integer code, and both UTF-8 streams including final newlines.
//! `changes` pins the whole-tree delta: relative path → dir/file(bytes)/symlink(target)
//! or null (removed); absence means no delta. File bytes in deltas are UTF-8 strings.
//! Only `{ROOT}` and `{VERSION}` in expected output/file content are expanded.
use serde::Deserialize;
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

pub struct Sandbox(PathBuf);

impl Sandbox {
    pub fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let base = std::env::temp_dir();
        let dir = loop {
            let path = base.join(format!(
                "t7-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match fs::create_dir(&path) {
                Ok(()) => break path.canonicalize().unwrap(),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("cannot create {path:?}: {e}"),
            }
        };
        let sandbox = Self(dir);
        for name in ["ws", "home", "tmp", "tmux", "test-tmp", "bin"] {
            fs::create_dir_all(sandbox.root().join(name)).unwrap();
        }
        sandbox
    }

    fn root(&self) -> PathBuf {
        self.0.join("root")
    }
    pub fn workspace(&self) -> PathBuf {
        self.root().join("ws")
    }

    fn run(&self, argv: &[&str]) -> (i32, Vec<u8>, Vec<u8>) {
        let root = self.root();
        // Sibling files, not pipes: even a noisy process cannot fill a pipe and deadlock.
        // They live outside the snapshotted child tree, and are removed on Drop.
        let out = self.0.join("stdout");
        let err = self.0.join("stderr");
        let mut child = Command::new(env!("CARGO_BIN_EXE_team-agent"))
            .args(argv)
            .current_dir(self.workspace())
            .env_clear()
            .env("HOME", root.join("home"))
            .env("TMPDIR", root.join("tmp"))
            .env("TMUX_TMPDIR", root.join("tmux"))
            .env("TEAM_AGENT_TEST_TMP", root.join("test-tmp"))
            .env("PATH", root.join("bin"))
            .env("LANG", "C")
            .env("LC_ALL", "C")
            .env("TZ", "UTC")
            .env("TERM", "dumb")
            .stdin(Stdio::null())
            .stdout(File::create(&out).unwrap())
            .stderr(File::create(&err).unwrap())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(2))
                }
                result => {
                    let _ = child.kill();
                    let _ = child.wait();
                    match result {
                        Ok(None) => panic!("CLI exceeded 15s deadline: {argv:?}"),
                        Err(e) => panic!("cannot wait for CLI {argv:?}: {e}"),
                        _ => unreachable!(),
                    }
                }
            }
        };
        (
            status.code().expect("CLI terminated by signal"),
            fs::read(out).unwrap(),
            fs::read(err).unwrap(),
        )
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).expect("remove isolated CLI sandbox");
    }
}

#[derive(Debug, PartialEq, Eq, Clone)]
enum Entry {
    Dir,
    File(Vec<u8>),
    Link(PathBuf),
}
type Tree = BTreeMap<PathBuf, Entry>;

fn snapshot(root: &Path) -> Tree {
    fn visit(root: &Path, dir: &Path, tree: &mut Tree) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let ty = entry.file_type().unwrap();
            let value = if ty.is_dir() {
                visit(root, &path, tree);
                Entry::Dir
            } else if ty.is_symlink() {
                Entry::Link(fs::read_link(&path).unwrap())
            } else if ty.is_file() {
                Entry::File(fs::read(&path).unwrap())
            } else {
                panic!("unexpected entry type at {path:?}")
            };
            tree.insert(path.strip_prefix(root).unwrap().to_owned(), value);
        }
    }
    let mut tree = Tree::new();
    visit(root, root, &mut tree);
    tree
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Stored {
    Dir,
    File(String),
    Link(String),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Row {
    argv: Vec<String>,
    code: i32,
    stdout: String,
    stderr: String,
    #[serde(default)]
    changes: BTreeMap<PathBuf, Option<Stored>>,
}

pub struct Group(std::vec::IntoIter<Row>);

impl Group {
    pub fn load(path: &Path) -> Self {
        let bytes = fs::read(path).unwrap_or_else(|e| panic!("cannot read golden {path:?}: {e}"));
        let rows: Vec<Row> = serde_json::from_slice(&bytes)
            .unwrap_or_else(|e| panic!("invalid golden {path:?}: {e}"));
        Self(rows.into_iter())
    }

    pub fn check(&mut self, sandbox: &Sandbox, argv: &[&str]) {
        let row = self
            .0
            .next()
            .unwrap_or_else(|| panic!("missing golden for {argv:?}"));
        assert_eq!(row.argv, argv, "golden argv differs");
        let root = sandbox.root();
        let expand = |s: &str| {
            s.replace("{VERSION}", env!("CARGO_PKG_VERSION"))
                .replace("{ROOT}", root.to_str().unwrap())
        };
        let before = snapshot(&root);
        let (code, stdout, stderr) = sandbox.run(argv);
        let after = snapshot(&root);
        let delta: BTreeMap<_, _> = before
            .keys()
            .chain(after.keys())
            .filter(|key| before.get(*key) != after.get(*key))
            .map(|key| (key.clone(), after.get(key).cloned()))
            .collect();
        let expected = row
            .changes
            .into_iter()
            .map(|(path, v)| {
                (
                    path,
                    v.map(|v| match v {
                        Stored::Dir => Entry::Dir,
                        Stored::Link(target) => Entry::Link(expand(&target).into()),
                        Stored::File(s) => Entry::File(expand(&s).into_bytes()),
                    }),
                )
            })
            .collect();
        assert_eq!(delta, expected, "sandbox delta for {argv:?}");
        assert_eq!(code, row.code, "exit code for {argv:?}");
        for (stream, bytes, expected) in [
            ("stdout", stdout, row.stdout),
            ("stderr", stderr, row.stderr),
        ] {
            // All frozen streams are UTF-8. Equality of valid Rust strings is byte equality;
            // no newline stripping, lossy decoding or receipt reserialization.
            let raw = std::str::from_utf8(&bytes)
                .unwrap_or_else(|e| panic!("non-UTF-8 {stream} for {argv:?}: {e}"));
            assert_eq!(raw, expand(&expected), "{stream} bytes for {argv:?}");
        }
    }
    pub fn finish(self) {
        assert_eq!(self.0.len(), 0, "orphan golden row(s)");
    }
}
