use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::fs::{File, OpenOptions};
use std::io::Read;
use std::path::PathBuf;
use std::process::{Child, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

const NODEPROBE_TIMEOUT: Duration = Duration::from_secs(2);
const NODEPROBE_OUTPUT_LIMIT: u64 = 1024 * 1024;
const NODEPROBE_KILL_GRACE: Duration = Duration::from_millis(100);
const NODEPROBE_RECEIPT_LIMIT: u64 = 64 * 1024;
const NODEPROBE_BINARY_LIMIT: u64 = 64 * 1024 * 1024;
const NODEPROBE_READ_CHUNK: usize = 64 * 1024;
const NODEPROBE_NAME: &str = "nodeprobe";
const NODEPROBE_RECEIPT_SUFFIX: &str = ".capability.json";
const NODEPROBE_RECEIPT_SCHEMA: &str = "nodeprobe-capability-v1";
const NODEPROBE_SOURCE_REPO: &str = "Florious95/team-agent-scratch/nodeprobe";
const NODEPROBE_SOURCE_COMMIT: &str = "ff316dc0afe8ab280e61d30934e7624579be6224";
const NODEPROBE_SOURCE_TREE: &str = "5217a41aa914ddcb72c27f39f1b4af9ead68b1b6";
const NODEPROBE_REPORT_SCHEMA: u64 = 1;
const NODEPROBE_CAPABILITIES: &[&str] = &["tmux.list-panes", "ps.pid_ppid_stat_comm"];
const NODEPROBE_FORBIDDEN: &[&str] = &[
    "tmux.capture-pane",
    "tmux.attach",
    "tmux.send-keys",
    "process.argv",
    "pane_body",
];

thread_local! {
    static TEST_NODEPROBE: std::cell::RefCell<Option<Vec<PathBuf>>> = const { std::cell::RefCell::new(None) };
    static TEST_RESOLVER_DELAY: std::cell::RefCell<Option<TestResolverDelay>> = const { std::cell::RefCell::new(None) };
}

static NODEPROBE_RESOLVER_ACTIVE: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Deserialize)]
struct NodeprobeCapabilityReceipt {
    schema: String,
    binary: String,
    binary_sha256: String,
    source_repo: String,
    source_commit: String,
    source_tree: String,
    target: String,
    report_schema: u64,
    capabilities: Vec<String>,
    forbidden: Vec<String>,
}

pub(crate) fn with_test_nodeprobe<R>(path: PathBuf, func: impl FnOnce() -> R) -> R {
    with_test_nodeprobe_candidates(vec![path], func)
}

pub(crate) fn with_test_nodeprobe_unbound<R>(path: PathBuf, func: impl FnOnce() -> R) -> R {
    with_test_nodeprobe_candidate(vec![path], func)
}

pub(crate) fn with_test_nodeprobe_candidates<R>(
    paths: Vec<PathBuf>,
    func: impl FnOnce() -> R,
) -> R {
    for path in &paths {
        write_test_capability_receipt(path);
    }
    with_test_nodeprobe_candidate(paths, func)
}

#[derive(Clone)]
pub(crate) struct ResolverDelaySignal {
    entered: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
}

impl ResolverDelaySignal {
    pub(crate) fn entered(&self) -> bool {
        self.entered.load(Ordering::Acquire)
    }

    pub(crate) fn finished(&self) -> bool {
        self.finished.load(Ordering::Acquire)
    }
}

#[derive(Clone)]
struct TestResolverDelay {
    delay: Duration,
    signal: ResolverDelaySignal,
}

pub(crate) fn with_test_nodeprobe_resolver_delay<R>(
    delay: Duration,
    func: impl FnOnce(&ResolverDelaySignal) -> R,
) -> R {
    struct Guard(Option<TestResolverDelay>);
    impl Drop for Guard {
        fn drop(&mut self) {
            TEST_RESOLVER_DELAY.with(|slot| *slot.borrow_mut() = self.0.take());
        }
    }
    let config = TestResolverDelay {
        delay,
        signal: ResolverDelaySignal {
            entered: Arc::new(AtomicBool::new(false)),
            finished: Arc::new(AtomicBool::new(false)),
        },
    };
    let signal = config.signal.clone();
    let previous = TEST_RESOLVER_DELAY.with(|slot| slot.replace(Some(config)));
    let _guard = Guard(previous);
    func(&signal)
}

fn with_test_nodeprobe_candidate<R>(paths: Vec<PathBuf>, func: impl FnOnce() -> R) -> R {
    struct Guard(Option<Vec<PathBuf>>);
    impl Drop for Guard {
        fn drop(&mut self) {
            TEST_NODEPROBE.with(|slot| *slot.borrow_mut() = self.0.take());
        }
    }
    let previous = TEST_NODEPROBE.with(|slot| slot.replace(Some(paths)));
    let _guard = Guard(previous);
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(func));
    let deadline = Instant::now() + NODEPROBE_TIMEOUT;
    while NODEPROBE_RESOLVER_ACTIVE.load(Ordering::Acquire) && Instant::now() < deadline {
        thread::yield_now();
    }
    let resolver_idle = !NODEPROBE_RESOLVER_ACTIVE.load(Ordering::Acquire);
    match outcome {
        Ok(result) => {
            assert!(
                resolver_idle,
                "test nodeprobe fixture ended while resolver worker was still active"
            );
            result
        }
        Err(payload) => std::panic::resume_unwind(payload),
    }
}

fn write_test_capability_receipt(path: &Path) {
    let binary_sha256 =
        sha256_file(path, Instant::now() + NODEPROBE_TIMEOUT).expect("test nodeprobe fixture hash");
    let receipt = json!({
        "schema": NODEPROBE_RECEIPT_SCHEMA,
        "binary": NODEPROBE_NAME,
        "binary_sha256": binary_sha256,
        "source_repo": NODEPROBE_SOURCE_REPO,
        "source_commit": NODEPROBE_SOURCE_COMMIT,
        "source_tree": NODEPROBE_SOURCE_TREE,
        "target": current_nodeprobe_target().expect("test target"),
        "report_schema": NODEPROBE_REPORT_SCHEMA,
        "capabilities": NODEPROBE_CAPABILITIES,
        "forbidden": NODEPROBE_FORBIDDEN,
    });
    std::fs::write(
        nodeprobe_receipt_path(path),
        serde_json::to_vec(&receipt).unwrap(),
    )
    .expect("write test nodeprobe capability receipt");
}

fn probe_registered_endpoints_with_test_nodeprobe(
    nodes: &[RegisteredNode],
) -> BTreeMap<String, Option<ProbeResult>> {
    let deadline = Instant::now() + NODEPROBE_TIMEOUT;
    let candidates = nodeprobe_candidates();
    let resolver_options = resolver_options();
    let mut endpoints = BTreeMap::new();
    let mut selected_binary = None;
    let mut resolved = false;
    for endpoint in nodes.iter().filter_map(|node| node.endpoint.as_deref()) {
        if endpoints.contains_key(endpoint) {
            continue;
        }
        if !resolved {
            selected_binary =
                resolve_nodeprobe_binary(candidates.clone(), deadline, resolver_options.clone());
            resolved = true;
        }
        let sampled = selected_binary.as_deref().and_then(|binary| {
            run_nodeprobe(binary, endpoint, deadline)
                .and_then(|bytes| parse_probe(&bytes, endpoint).ok())
        });
        endpoints.insert(endpoint.to_string(), sampled);
    }
    endpoints
}

fn run_nodeprobe(binary: &Path, endpoint: &str, deadline: Instant) -> Option<Vec<u8>> {
    if Instant::now() >= deadline {
        return None;
    }
    let mut child = spawn_nodeprobe(binary, endpoint)?;
    let stdout = match child.stdout.take() {
        Some(stdout) => stdout,
        None => {
            terminate_nodeprobe(&mut child);
            return None;
        }
    };
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut bytes = Vec::new();
        let read = stdout
            .take(NODEPROBE_OUTPUT_LIMIT + 1)
            .read_to_end(&mut bytes);
        let _ = tx.send(read.map(|_| bytes));
    });
    loop {
        let now = Instant::now();
        if now >= deadline {
            terminate_nodeprobe(&mut child);
            let _ = rx.recv_timeout(NODEPROBE_KILL_GRACE);
            return None;
        }
        let slice = deadline
            .saturating_duration_since(now)
            .min(Duration::from_millis(20));
        match rx.recv_timeout(slice) {
            Ok(Ok(bytes)) => {
                let status = wait_child_bounded(&mut child, deadline)?;
                if !status.success() || bytes.len() as u64 > NODEPROBE_OUTPUT_LIMIT {
                    terminate_nodeprobe(&mut child);
                    return None;
                }
                return Some(bytes);
            }
            Ok(Err(_)) => {
                terminate_nodeprobe(&mut child);
                return None;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => match child.try_wait() {
                Ok(Some(status)) => {
                    if !status.success() {
                        terminate_nodeprobe(&mut child);
                        let leftover = deadline.saturating_duration_since(Instant::now());
                        let _ = rx.recv_timeout(leftover.min(NODEPROBE_KILL_GRACE));
                        return None;
                    }
                }
                Ok(None) => {}
                Err(_) => {
                    terminate_nodeprobe(&mut child);
                    return None;
                }
            },
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                terminate_nodeprobe(&mut child);
                return None;
            }
        }
    }
}

fn wait_child_bounded(child: &mut Child, deadline: Instant) -> Option<ExitStatus> {
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(5)),
            Ok(None) => {
                terminate_nodeprobe(child);
                return None;
            }
            Err(_) => {
                terminate_nodeprobe(child);
                return None;
            }
        }
    }
}

fn terminate_nodeprobe(child: &mut Child) {
    #[cfg(unix)]
    {
        let pid = child.id() as i32;
        let _ = unsafe { libc::killpg(pid, libc::SIGKILL) };
    }
    let _ = child.kill();
    let deadline = Instant::now() + NODEPROBE_KILL_GRACE;
    while Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => return,
            Ok(None) => thread::sleep(Duration::from_millis(5)),
        }
    }
}

fn spawn_nodeprobe(binary: &Path, endpoint: &str) -> Option<Child> {
    let flag = if Path::new(endpoint).is_absolute() {
        "-S"
    } else {
        "-L"
    };
    let mut command = Command::new(binary);
    command.arg(flag).arg(endpoint);
    configure_nodeprobe_command(&mut command);
    command.spawn().ok()
}

#[derive(Clone, Default)]
struct ResolverOptions {
    #[cfg(test)]
    delay_after_selection: Option<TestResolverDelay>,
}

fn resolver_options() -> ResolverOptions {
    #[cfg(test)]
    {
        return ResolverOptions {
            delay_after_selection: TEST_RESOLVER_DELAY.with(|slot| slot.borrow().clone()),
        };
    }
    #[cfg(not(test))]
    {
        ResolverOptions::default()
    }
}
