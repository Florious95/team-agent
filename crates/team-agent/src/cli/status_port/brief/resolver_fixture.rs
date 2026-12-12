// A resolver that is stuck in an uninterruptible filesystem syscall may outlive
// the caller deadline. It owns only its candidate work; the active gate prevents
// repeated status calls from accumulating more detached resolver threads.
struct ResolverActiveGuard {
    #[cfg(test)]
    finished_signal: Option<ResolverDelaySignal>,
}

impl Drop for ResolverActiveGuard {
    fn drop(&mut self) {
        NODEPROBE_RESOLVER_ACTIVE.store(false, Ordering::Release);
        #[cfg(test)]
        if let Some(signal) = self.finished_signal.take() {
            signal.finished.store(true, Ordering::Release);
        }
    }
}

fn resolve_nodeprobe_binary(
    candidates: Vec<PathBuf>,
    deadline: Instant,
    options: ResolverOptions,
) -> Option<PathBuf> {
    #[cfg(not(test))]
    let _ = options;
    if Instant::now() >= deadline || NODEPROBE_RESOLVER_ACTIVE.swap(true, Ordering::AcqRel) {
        return None;
    }
    let (tx, rx) = mpsc::sync_channel(1);
    let worker = thread::Builder::new()
        .name("team-agent-nodeprobe-resolver".to_string())
        .spawn(move || {
            #[cfg(test)]
            let delay_signal = options
                .delay_after_selection
                .as_ref()
                .map(|config| config.signal.clone());
            let _guard = ResolverActiveGuard {
                #[cfg(test)]
                finished_signal: delay_signal,
            };
            let result = select_nodeprobe_binary(candidates, deadline);
            if result.is_some() {
                #[cfg(test)]
                if let Some(config) = options.delay_after_selection {
                    config.signal.entered.store(true, Ordering::Release);
                    thread::sleep(config.delay);
                }
            }
            let _ = tx.send(result);
        });
    if worker.is_err() {
        NODEPROBE_RESOLVER_ACTIVE.store(false, Ordering::Release);
        return None;
    }
    let timeout = deadline.saturating_duration_since(Instant::now());
    // Only the caller may turn a timely result into a child process. A late
    // resolver result is dropped with the receiver and can never spawn probe.
    match rx.recv_timeout(timeout) {
        Ok(Some(binary)) if Instant::now() < deadline => Some(binary),
        Ok(_) | Err(_) => None,
    }
}

fn select_nodeprobe_binary(candidates: Vec<PathBuf>, deadline: Instant) -> Option<PathBuf> {
    for candidate in candidates {
        if Instant::now() >= deadline {
            return None;
        }
        if let Some(binary) = validate_nodeprobe_candidate(&candidate, deadline) {
            return Some(binary);
        }
    }
    None
}

fn nodeprobe_candidates() -> Vec<PathBuf> {
    #[cfg(test)]
    {
        let override_bins = TEST_NODEPROBE.with(|slot| slot.borrow().clone());
        if let Some(paths) = override_bins {
            return paths;
        }
    }
    let mut candidates = std::env::var_os("PATH")
        .map(|path| {
            std::env::split_paths(&path)
                .map(|entry| entry.join(NODEPROBE_NAME))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    if let Some(home) = std::env::var_os("HOME") {
        candidates.push(PathBuf::from(home).join(".local/bin").join(NODEPROBE_NAME));
    }
    candidates
}

fn validate_nodeprobe_candidate(path: &Path, deadline: Instant) -> Option<PathBuf> {
    if Instant::now() >= deadline {
        return None;
    }
    let metadata = std::fs::metadata(path).ok()?;
    if !metadata.is_file() || !is_executable(&metadata) {
        return None;
    }
    let receipt_path = nodeprobe_receipt_path(path);
    let receipt_metadata = std::fs::metadata(&receipt_path).ok()?;
    if !receipt_metadata.is_file() || receipt_metadata.len() > NODEPROBE_RECEIPT_LIMIT {
        return None;
    }
    let receipt: NodeprobeCapabilityReceipt = serde_json::from_slice(&read_bounded_file(
        &receipt_path,
        NODEPROBE_RECEIPT_LIMIT,
        deadline,
    )?)
    .ok()?;
    if !valid_nodeprobe_receipt(&receipt, path) || Instant::now() >= deadline {
        return None;
    }
    let digest = sha256_file(path, deadline)?;
    (digest == receipt.binary_sha256).then_some(path.to_path_buf())
}

fn valid_nodeprobe_receipt(receipt: &NodeprobeCapabilityReceipt, binary: &Path) -> bool {
    receipt.schema == NODEPROBE_RECEIPT_SCHEMA
        && binary.file_name().and_then(|name| name.to_str()) == Some(NODEPROBE_NAME)
        && receipt.binary == NODEPROBE_NAME
        && valid_sha256(&receipt.binary_sha256)
        && receipt.source_repo == NODEPROBE_SOURCE_REPO
        && receipt.source_commit == NODEPROBE_SOURCE_COMMIT
        && receipt.source_tree == NODEPROBE_SOURCE_TREE
        && current_nodeprobe_target().is_some_and(|target| receipt.target == target)
        && receipt.report_schema == NODEPROBE_REPORT_SCHEMA
        && same_string_set(&receipt.capabilities, NODEPROBE_CAPABILITIES)
        && same_string_set(&receipt.forbidden, NODEPROBE_FORBIDDEN)
}

fn valid_sha256(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn same_string_set(actual: &[String], expected: &[&str]) -> bool {
    let mut actual = actual.to_vec();
    actual.sort_unstable();
    let mut expected = expected
        .iter()
        .map(|value| (*value).to_string())
        .collect::<Vec<_>>();
    expected.sort_unstable();
    actual == expected
}

fn nodeprobe_receipt_path(binary: &Path) -> PathBuf {
    let name = binary
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(NODEPROBE_NAME);
    binary.with_file_name(format!("{name}{NODEPROBE_RECEIPT_SUFFIX}"))
}

fn read_bounded_file(path: &Path, limit: u64, deadline: Instant) -> Option<Vec<u8>> {
    let metadata = std::fs::metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() > limit {
        return None;
    }
    let mut file = open_readonly_nonblocking(path)?;
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    let mut chunk = [0u8; NODEPROBE_READ_CHUNK];
    loop {
        if Instant::now() >= deadline {
            return None;
        }
        let read = file.read(&mut chunk).ok()?;
        if read == 0 {
            return Some(bytes);
        }
        bytes.extend_from_slice(&chunk[..read]);
        if bytes.len() as u64 > limit {
            return None;
        }
    }
}

fn sha256_file(path: &Path, deadline: Instant) -> Option<String> {
    let metadata = std::fs::metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() > NODEPROBE_BINARY_LIMIT {
        return None;
    }
    let mut file = open_readonly_nonblocking(path)?;
    let mut hasher = Sha256::new();
    let mut chunk = [0u8; NODEPROBE_READ_CHUNK];
    let mut total = 0u64;
    loop {
        if Instant::now() >= deadline {
            return None;
        }
        let read = file.read(&mut chunk).ok()?;
        if read == 0 {
            return Some(format!("{:x}", hasher.finalize()));
        }
        total = total.saturating_add(read as u64);
        if total > NODEPROBE_BINARY_LIMIT {
            return None;
        }
        hasher.update(&chunk[..read]);
    }
}

fn open_readonly_nonblocking(path: &Path) -> Option<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    options.open(path).ok()
}

fn is_executable(metadata: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        true
    }
}

fn current_nodeprobe_target() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => Some("aarch64-apple-darwin"),
        ("macos", "x86_64") => Some("x86_64-apple-darwin"),
        ("linux", "aarch64") => Some("aarch64-unknown-linux-gnu"),
        ("linux", "x86_64") => Some("x86_64-unknown-linux-gnu"),
        ("windows", "x86_64") => Some("x86_64-pc-windows-msvc"),
        _ => None,
    }
}

fn configure_nodeprobe_command(command: &mut Command) {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
}

fn parse_probe(bytes: &[u8], requested_endpoint: &str) -> Result<ProbeResult, ()> {
    let value: Value = serde_json::from_slice(bytes).map_err(|_| ())?;
    if value.get("schema_version").and_then(Value::as_u64) != Some(1) {
        return Err(());
    }
    if probe_has_error(&value) {
        return Err(());
    }
    let report_socket = value.get("socket").and_then(Value::as_str).ok_or(())?;
    if report_socket != requested_endpoint {
        return Err(());
    }
    let nodes = value
        .get("nodes")
        .and_then(Value::as_array)
        .ok_or(())?
        .iter()
        .filter_map(|node| parse_probe_node(node, report_socket))
        .collect();
    Ok(ProbeResult { nodes, ..Default::default() })
}

fn probe_has_error(value: &Value) -> bool {
    match value.get("error") {
        None | Some(Value::Null) => false,
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(map)) => !map.is_empty(),
        Some(_) => true,
    }
}

fn parse_probe_node(value: &Value, report_socket: &str) -> Option<ProbeNode> {
    Some(ProbeNode {
        // The accepted producer binds the socket once at the report envelope
        // and omits the redundant per-node field. An explicit node socket is
        // still preserved for strict mismatch rejection below.
        socket: non_empty(value, "socket").unwrap_or_else(|| report_socket.to_string()),
        session: non_empty(value, "session")?,
        window: non_empty(value, "window_name")?,
        pane: non_empty(value, "pane_id")?,
        provider: non_empty(value, "provider")?,
        activity: non_empty(value, "activity")?,
        health: non_empty(value, "health")?,
        session_name: value
            .get("session_name")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_string),
        evidence_method: value
            .pointer("/evidence/method")
            .and_then(Value::as_str)
            .map(str::to_string),
    })
}

fn non_empty(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn project_node(node: &RegisteredNode, probe: Option<&Option<ProbeResult>>) -> BriefNode {
    project_node_with_attach(node, probe).0
}
