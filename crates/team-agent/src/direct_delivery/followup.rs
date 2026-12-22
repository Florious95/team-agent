//! Delayed submit is a new observation of the original pane, never a retry of delivery.
use super::*;
use team_agent_contract::contract::delivery::InputSurface;
use team_agent_contract::providers::{claude, codex, cursor, grok_build, pi};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Target {
    pub endpoint: Endpoint,
    provider: String,
    identity: String,
    pid: u32,
    lock_dir: PathBuf,
    birth: Option<String>,
    pub submitted_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    editor_generation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    native: Option<NativeSubmission>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct NativeSubmission {
    instance: String,
    generation: u64,
    header: String,
    token: String,
    prompt: bool,
    fingerprint: String,
}

pub(super) fn eligible(agent: &str, info: &Value) -> bool {
    #[cfg(unix)]
    if crate::pi_rpc::selected(info) { return false; }
    let provider = canonical_dialect(info["provider"].as_str().unwrap_or(""));
    if agent == "leader" {
        // Antigravity's one-Enter dialect has no verified editor readback.
        info["provider_attribution"] == "attributed" && provider != "agy"
    } else {
        matches!(provider.as_str(), "pi" | "claude")
    }
}

pub(crate) fn fingerprint(text: &str) -> String {
    // The readers strip display padding from each row. Preserve word boundaries,
    // blank rows and all interior spacing; a substring or whitespace-free match is unsafe.
    let visible = text.lines().map(str::trim).collect::<Vec<_>>().join("\n");
    format!("{:x}", Sha256::digest(visible.trim().as_bytes()))
}

enum RowMatch { Complete, Prefix, Different }

// A display row may end inside a word or at whitespace the editor stripped.
// Consume the entire paste in order; each logical newline still needs its own
// row break. Never compare whitespace-free strings or a visible suffix.
fn compare_wrapped_rows(input: &str, paste: &str) -> RowMatch {
    let mut rows = input.lines().map(str::trim);
    for mut line in paste.trim().lines().map(str::trim) {
        loop {
            let Some(row) = rows.next() else { return RowMatch::Prefix };
            let Some(rest) = line.strip_prefix(row) else { return RowMatch::Different };
            if rest.is_empty() { break; }
            if row.is_empty() { return RowMatch::Different; }
            line = rest.trim_start();
        }
    }
    if rows.next().is_none() { RowMatch::Complete } else { RowMatch::Different }
}

// Fixed classes only: no frame, message, command output or path enters a sidecar.
pub(crate) type Verdict = (&'static str, &'static str);

pub(crate) struct SubmittedMessage<'a> {
    pub fingerprint: &'a str,
    pub rendered: Option<&'a str>,
    pub task_id: Option<&'a str>,
    pub pressed: bool,
}

const UNREADABLE: &str = "unconfirmed(surface_unreadable)";
const CHANGED: &str = "unconfirmed(carrier_changed)";
pub(crate) const LATE: Verdict = ("unconfirmed(deadline)", "window_expired");

fn probe_error(error: &str) -> Verdict {
    if error.starts_with("pane_gone") || error == "recipient_provider_exited" {
        ("unconfirmed(pane_gone)", "pane_exited_or_absent")
    } else if error.contains("timeout") { (UNREADABLE, "tmux_timeout") }
    else if error.starts_with("identity_mismatch") { (CHANGED, "identity_changed") }
    else { (UNREADABLE, "tmux_observation_failed") }
}

// A challenge carries no input bytes. Only this request's live reply is usable.
fn pi_editor(root: &Path, deadline: Instant) -> Option<Value> {
    let name = format!("editor-probe-{}", crate::provider::adapter::next_session_token());
    let probe = root.join(&name);
    std::fs::File::create_new(&probe).ok()?;
    let response = root.join("editor-observation");
    let until = deadline.min(Instant::now() + Duration::from_millis(250));
    let mut result = None;
    while Instant::now() < until {
        if let Some(state) = std::fs::read(&response).ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok()).filter(|v| v["name"] == name) {
            result = Some(state);
            break;
        }
        std::thread::sleep(Duration::from_millis(10).min(until.saturating_duration_since(Instant::now())));
    }
    let _ = std::fs::remove_file(probe);
    result
}

impl Target {
    pub(crate) fn pi_worker(&self) -> bool {
        self.native.is_none() && self.provider == "pi" && self.endpoint.agent != "leader"
    }

    pub(super) fn at_submit(endpoint: &Endpoint, info: &Value, identity: String, expected_pid: Option<u32>, entered_at: i64) -> Self {
        let pid = expected_pid.or_else(|| identity.split('|').nth(1)?.parse().ok()).unwrap_or(0);
        let birth = crate::lifecycle::carrier::birth_identity(pid);
        let mut target = Self { endpoint: endpoint.clone(), identity, pid, birth, lock_dir: std::env::temp_dir(),
            submitted_at_ms: chrono::Utc::now().timestamp_millis(), editor_generation: None,
            provider: canonical_dialect(info["provider"].as_str().unwrap_or(&endpoint.dialect)), native: None };
        // A turn can be recorded before tmux returns or the task receipt is saved.
        if target.pi_worker() || target.provider == "claude" {
            target.submitted_at_ms = entered_at;
        }
        if target.pi_worker() {
            target.editor_generation = info["pi_editor_generation"].as_str().map(str::to_owned);
        }
        target
    }

    #[cfg(unix)]
    pub(super) fn native(endpoint: &Endpoint, identity: String, seat: &team_agent_contract::orchestration::store::SeatRecord,
        rendered: &str, content: &str) -> Result<Self, String> {
        let carrier = &seat.physical_target().map_err(|e| e.to_string())?.process.identity;
        let (header, rest) = rendered.split_once(":\n\n").ok_or("native submission header missing")?;
        let (body, token) = rest.rsplit_once("\n\n").ok_or("native submission token missing")?;
        Ok(Self { endpoint: endpoint.clone(), identity, pid: carrier.pid, birth: Some(carrier.birth_identity.clone()),
            lock_dir: std::env::temp_dir(), submitted_at_ms: chrono::Utc::now().timestamp_millis(),
            provider: canonical_dialect(seat.provider.as_str()), editor_generation: None,
            native: Some(NativeSubmission { instance: seat.identity.instance.as_str().into(), generation: seat.identity.generation.0,
                header: header.into(), token: token.into(), prompt: body != content, fingerprint: fingerprint(rendered) }) })
    }

    pub(crate) fn check(&self, workspace: &Path, team: &str, message: SubmittedMessage<'_>,
        deadline: Instant, journal: impl FnOnce() -> Result<(), String>,
    ) -> Result<Verdict, String> {
        // Only repeatable observations share the short Pi sample. The action
        // uses the original ticket deadline, still capped per native command.
        let sample = if self.pi_worker() {
            deadline.min(Instant::now() + Duration::from_secs(1))
        } else {
            deadline
        };
        let endpoint = &self.endpoint;
        let mut expected = message.fingerprint;
        let mut reconstructed = None;
        if let Some(native) = &self.native {
            expected = &native.fingerprint;
            reconstructed = message.rendered.and_then(|text| {
                let (_, body) = text.split_once(":\n\n")?;
                let prompt = if native.prompt {
                    #[cfg(unix)] {
                        let (_, seat) = directory(workspace, Some(team)).ok()?.native_seat(&endpoint.agent).ok()??;
                        if seat.identity.instance.as_str() != native.instance || seat.identity.generation.0 != native.generation { return None; }
                        let receipt = seat.resources.iter().find(|r| r.kind == team_agent_contract::contract::descriptor::ResourceKind::Prompt
                            && r.owner == seat.identity && r.exclusive)?;
                        format!("{}\n\n", std::fs::read_to_string(receipt.path.path()).ok()?)
                    }
                    #[cfg(not(unix))] { return None; }
                } else { String::new() };
                Some(format!("{}:\n\n{prompt}{body}\n\n{}", native.header, native.token))
            });
        }
        let original = reconstructed.as_deref().or(message.rendered).filter(|text| fingerprint(text) == expected);
        let consumption = |deadline| {
            if let Some(original) = original {
                let consumed = directory(workspace, Some(team)).ok().is_some_and(|dir| {
                    dir.recipient(&endpoint.agent).is_ok_and(|row| {
                        // Pi submits trim() of the whole editor, never of individual lines.
                        let text = if self.pi_worker() {
                            original.trim()
                        } else {
                            original
                        };
                        (self.native.is_none()
                            || row["session_id"].as_str().is_some_and(|id| !id.is_empty()))
                            && crate::provider::session::capture::recorded_user_turn(
                                row,
                                &self.provider,
                                text,
                                self.submitted_at_ms,
                            )
                    })
                });
                if consumed {
                    return Some(("not_needed(consumed)", "native_user_turn"));
                }
            }
            if message
                .task_id
                .filter(|id| !id.is_empty())
                .is_some_and(|task| {
                    crate::inbox_store::recipient_result_after(
                        workspace,
                        team,
                        &endpoint.agent,
                        task,
                        self.submitted_at_ms,
                        deadline,
                    )
                })
            {
                return Some(("not_needed(consumed)", "task_result"));
            }
            None
        };
        if let Some(verdict) = consumption(sample) { return Ok(verdict); }
        if Instant::now() >= deadline { return Ok(LATE); }
        if Instant::now() >= sample { return Ok((UNREADABLE, "observation_timeout")); }
        // Use the socket observed at delivery, not the executor's default namespace.
        let socket = self.identity.split('|').nth(3).filter(|s| !s.is_empty()).unwrap_or(&endpoint.socket);
        let pane = &endpoint.pane_id;
        let verify = |deadline| {
            let live = pane_identity(socket, pane, deadline).map_err(|e| probe_error(&e))?;
            if live != self.identity || self.birth.is_none()
                || (self.native.is_none() && crate::lifecycle::carrier::birth_identity(self.pid) != self.birth) { return Err((CHANGED, "identity_changed")); }
            let changed = (CHANGED, "registration_changed");
            let dir = directory(workspace, Some(team)).map_err(|_| changed)?;
            #[cfg(unix)]
            if self.provider == "pi" {
                let unreadable = (UNREADABLE, "pi_probe_unavailable");
                let pi = pi_pane::observe(endpoint, deadline).map_err(|_| unreadable)?;
                if pi.rpc { return Err(changed); }
                pi.verify_bound(&dir, endpoint, deadline).map_err(|err| {
                    if pi_pane::identity_changed(&err) { changed } else { unreadable }
                })?;
            }
            #[cfg(unix)]
            if let Some(native) = &self.native {
                let (_, seat) = dir.native_seat(&endpoint.agent).map_err(|_| changed)?.ok_or(changed)?;
                let carrier = &seat.physical_target().map_err(|_| changed)?.process.identity;
                if seat.identity.instance.as_str() != native.instance || seat.identity.generation.0 != native.generation
                    || carrier.pid != self.pid || Some(&carrier.birth_identity) != self.birth.as_ref()
                    || seat.pane != *pane || seat.endpoint != endpoint.socket { return Err(changed); }
                return dir.verify_endpoint(&endpoint.agent, endpoint, deadline).map_err(|_| changed);
            }
            let row = dir.recipient(&endpoint.agent).map_err(|_| changed)?;
            let (current, legacy) = dir.resolved_endpoint(&endpoint.agent).map_err(|_| changed)?;
            if crate::lifecycle::carrier::pane_pid(row).is_some_and(|pid| pid != self.pid)
                || (self.pi_worker() && (self.editor_generation.is_none() || row["pi_editor_generation"].as_str() != self.editor_generation.as_deref()))
                || !legacy || !eligible(&endpoint.agent, row) || current.pane_id != *pane
                || current.socket != endpoint.socket || current.dialect != endpoint.dialect
                || row["pane_birth_identity"].as_str().zip(self.birth.as_deref())
                    .is_some_and(|(recorded, actual)| crate::lifecycle::carrier::pane_pid(row) == Some(self.pid) && recorded != actual)
            { return Err(changed); }
            verify_identity(socket, pane, &self.identity, Some(self.pid), deadline).map_err(|e| probe_error(&e))?;
            dir.verify_endpoint(&endpoint.agent, endpoint, deadline).map_err(|_| changed)
        };
        let _guard = match input_lock_in(&self.lock_dir, &self.identity, pane, sample) {
            Ok(guard) => guard,
            Err(e) if e.starts_with("input_contention_timeout") => return Ok(("unconfirmed(deadline)", "lock_busy")),
            Err(_) => return Ok((UNREADABLE, "input_lock_unavailable")),
        };
        if let Err(verdict) = verify(sample) {
            return Ok(verdict);
        }
        let submit = || {
            // An unreadable mode is still an observation, not a rejected cancellation.
            let cancel = match pane_in_copy_mode(socket, pane, deadline) {
                Ok(active) => active,
                Err(_) if Instant::now() >= deadline => return Ok(LATE),
                Err(e) if e == INVALID_MODE => return Ok((UNREADABLE, "invalid_mode")),
                Err(e) if e.contains("timeout") => return Ok((UNREADABLE, "tmux_timeout")),
                Err(_) => return Ok((UNREADABLE, "mode_observation_failed")),
            };
            if self.pi_worker() {
                if let Some(verdict) = consumption(deadline) {
                    return Ok(verdict);
                }
            }
            let binding = verify(deadline);
            if Instant::now() >= deadline {
                return Ok(LATE);
            }
            if let Err(verdict) = binding {
                return Ok(verdict);
            }
            press_enter(socket, pane, cancel, deadline, journal)
        };
        let capture = || match native_output(
            tmux(socket).args(["capture-pane", "-p", "-t", pane]),
            sample,
        ) {
            Ok(frame) if frame.success => Ok(frame),
            Ok(_) => Err((UNREADABLE, "tmux_capture_failed")),
            Err(e) => Err(probe_error(&e)),
        };
        if self.pi_worker() {
            let Some(original) = original else { return Ok((UNREADABLE, "original_unavailable")); };
            let root = crate::lifecycle::launch::pi_mcp::pi_runtime_root(workspace, team, &endpoint.agent);
            let Some(editor) = pi_editor(&root, sample) else { return Ok((UNREADABLE, "editor_unavailable")); };
            if editor["generation"].as_str() != self.editor_generation.as_deref() {
                return Ok((CHANGED, "editor_generation_changed"));
            }
            let digest = format!("{:x}", Sha256::digest(original.trim().as_bytes()));
            if editor["accepted"]["at"].as_i64().is_some_and(|at| at > self.submitted_at_ms)
                && editor["accepted"]["digest"] == digest {
                return Ok(("not_needed(consumed)", "native_input"));
            }
            if editor["selecting"] != false { return Ok((UNREADABLE, "editor_obscured")); }
            if editor["empty"] == true { return Ok(("not_needed", "empty_editor")); }
            if editor["digest"] != digest { return Ok(("not_needed", "different_input")); }
            if editor["idle"] != true { return Ok((UNREADABLE, "editor_busy")); }
            if let Err(verdict) = verify(sample) { return Ok(verdict); }
            let frame = match capture() { Ok(frame) => frame, Err(v) => return Ok(v) };
            // A compact selector also has two rulers, while getEditorText still
            // returns the hidden draft. Reject foreign rows (e.g. Enter to select)
            // inside the viewport, never assistant output or the spinner above it.
            let Some((_, view)) = pi::interaction::composer_status(&frame.stdout) else {
                return Ok((UNREADABLE, "composer_not_found"));
            };
            if view.is_empty() || view.lines().any(|row| !original.contains(row) && !row.starts_with("[paste #")) {
                return Ok((UNREADABLE, "editor_obscured"));
            }
            if editor["editedAt"].as_i64().is_none_or(|at| at > self.submitted_at_ms) {
                return Ok(("not_needed", "editor_changed"));
            }
            if Instant::now() >= deadline { return Ok(LATE); }
            if message.pressed { return Ok(("unconfirmed(pending)", "original_still_in_editor")); }
            return submit();
        }
        let frame = match capture() { Ok(frame) => frame, Err(v) => return Ok(v) };
        if self.native.is_some() && self.provider == "claude" && !matches!(claude::interaction::surface(&frame.stdout),
            InputSurface::Busy | InputSurface::ComposerReady | InputSurface::ComposerContainsPaste) {
            return Ok((UNREADABLE, "composer_not_found"));
        }
        let native_codex = self.native.is_some() && self.provider == "codex";
        let view = if native_codex {
            codex::interaction::complete_composer_status(&frame.stdout).ok_or("composer_incomplete")
        } else {
            current_input(&self.provider, &frame.stdout, || {
                pane_width(socket, pane, sample)
            })
        };
        let (busy, input) = match view {
            Ok(view) => view,
            Err(detail) => return Ok((UNREADABLE, detail)),
        };
        if input.trim().is_empty() {
            // Only legacy Claude lacks evidence distinguishing a cleared input
            // from a lost paste here. Keep each other provider's empty verdict.
            return Ok(if self.native.is_none() && self.provider == "claude" {
                ("unconfirmed(empty_composer)", "consumption_unproven")
            } else {
                ("not_needed", "different_input")
            });
        }
        if fingerprint(&input) != expected {
            if ["[Pasted ", "[Pasted: ", "[paste #", "^[[Pasted "].iter().any(|prefix| input.starts_with(prefix)) {
                return Ok(("unconfirmed(folded_paste)", "capsule_identity_unproven"));
            }
            if !native_codex && !input.contains('\n') {
                return Ok(("not_needed", "different_input"));
            }
            let Some(original) = original else { return Ok((UNREADABLE, "original_unavailable")); };
            match compare_wrapped_rows(&input, original) {
                RowMatch::Complete => {}
                RowMatch::Prefix if native_codex => return Ok((UNREADABLE, "composer_incomplete")),
                _ => return Ok(("not_needed", "different_input")),
            }
        }
        // Only a positive, still-bound observation can authorize a key or an alert.
        if busy {
            if let Err(verdict) = verify(deadline) {
                return Ok(verdict);
            }
            if Instant::now() >= deadline {
                return Ok(LATE);
            }
            return Ok(("failed(busy)", "matching_input_busy"));
        }
        submit()
    }
}

fn press_enter(
    socket: &str,
    pane: &str,
    cancel: bool,
    deadline: Instant,
    journal: impl FnOnce() -> Result<(), String>,
) -> Result<Verdict, String> {
    journal()?;
    let interrupted = |error: &str, fallback| {
        let detail = if Instant::now() >= deadline {
            LATE.1
        } else if error.contains("timeout") {
            "tmux_timeout"
        } else {
            fallback
        };
        ("failed(interrupted)", detail)
    };
    if cancel {
        match send_mode_cancel(socket, pane, deadline) {
            Ok(result) if result.success => {}
            Ok(result) if result.code.is_some() => {
                return Ok(("failed(mode_cancel)", "mode_cancel_rejected"))
            }
            Ok(_) => return Ok(("failed(interrupted)", "mode_cancel_unconfirmed")),
            Err(error) => return Ok(interrupted(&error, "mode_cancel_unconfirmed")),
        }
    }
    Ok(
        match native_output(
            tmux(socket).args(["send-keys", "-t", pane, "Enter"]),
            deadline,
        ) {
            Ok(result) if result.success => ("submitted", "enter_confirmed"),
            Ok(_) => ("failed(interrupted)", "enter_unconfirmed"),
            Err(error) => interrupted(&error, "enter_unconfirmed"),
        },
    )
}

pub(crate) fn raw_input_matches(provider: &str, frame: &str, text: &str) -> bool {
    let Ok((_, input)) = current_input(provider, frame, || None) else {
        return false;
    };
    !input.trim().is_empty()
        && (fingerprint(&input) == fingerprint(text)
            || matches!(compare_wrapped_rows(&input, text), RowMatch::Complete))
}

fn current_input(
    provider: &str,
    frame: &str,
    width: impl FnOnce() -> Option<usize>,
) -> Result<(bool, String), &'static str> {
    match provider {
        "claude" => {
            if claude::interaction::surface(frame) == InputSurface::StartupRiskWarning { return Err("startup_prompt"); }
            crate::provider::claude_composer(frame, width)
                .map(|(s, text)| (s == InputSurface::Busy, text))
        }
        "pi" => return pi::interaction::complete_composer_status(frame).ok_or_else(|| {
            if pi::interaction::composer_status(frame).is_some() { "scrolled_editor" } else { "composer_not_found" }
        }),
        "codex" => codex::interaction::composer_status(frame),
        "cursor" => cursor::interaction::composer_status(frame),
        "grok" => grok_build::interaction::composer_status(frame),
        "kiro" | "kiro-cli" => team_agent_contract::kiro::interaction::composer_status(frame)
            .and_then(|(busy, text)| text.map(|text| (busy, text))),
        _ => None,
    }.ok_or("composer_not_found")
}
