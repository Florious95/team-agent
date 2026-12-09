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
}

pub(super) fn eligible(agent: &str, info: &Value) -> bool {
    if agent == "leader" { info["provider_attribution"] == "attributed" }
    else { matches!(canonical_dialect(info["provider"].as_str().unwrap_or("")).as_str(), "pi" | "claude") }
}

pub(crate) fn fingerprint(text: &str) -> String {
    // The readers strip display padding from each row. Preserve word boundaries,
    // blank rows and all interior spacing; a substring or whitespace-free match is unsafe.
    let visible = text.lines().map(str::trim).collect::<Vec<_>>().join("\n");
    format!("{:x}", Sha256::digest(visible.trim().as_bytes()))
}

// A display row may end inside a word or at whitespace the editor stripped.
// Consume the entire paste in order; each logical newline still needs its own
// row break. Never compare whitespace-free strings or a visible suffix.
fn matches_wrapped_rows(input: &str, paste: &str) -> bool {
    let mut rows = input.lines().map(str::trim);
    for mut line in paste.trim().lines().map(str::trim) {
        loop {
            let Some(row) = rows.next() else { return false };
            let Some(rest) = line.strip_prefix(row) else { return false };
            if rest.is_empty() { break; }
            if row.is_empty() { return false; }
            line = rest.trim_start();
        }
    }
    rows.next().is_none()
}

// Fixed classes only: no frame, message, command output or path enters a sidecar.
pub(crate) type Verdict = (&'static str, &'static str);

pub(crate) struct SubmittedMessage<'a> {
    pub fingerprint: &'a str,
    pub rendered: Option<&'a str>,
    pub task_id: Option<&'a str>,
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

impl Target {
    pub(super) fn at_submit(endpoint: &Endpoint, info: &Value, identity: String, expected_pid: Option<u32>) -> Self {
        let pid = expected_pid.or_else(|| identity.split('|').nth(1)?.parse().ok()).unwrap_or(0);
        let birth = crate::lifecycle::carrier::birth_identity(pid);
        Self { endpoint: endpoint.clone(), identity, pid, birth, lock_dir: std::env::temp_dir(), submitted_at_ms: chrono::Utc::now().timestamp_millis(),
            provider: canonical_dialect(info["provider"].as_str().unwrap_or(&endpoint.dialect)) }
    }

    pub(crate) fn check(&self, workspace: &Path, team: &str, message: SubmittedMessage<'_>,
        deadline: Instant, journal: impl FnOnce() -> Result<(), String>,
    ) -> Result<Verdict, String> {
        let endpoint = &self.endpoint;
        let original = message.rendered.filter(|text| fingerprint(text) == message.fingerprint);
        if let Some(original) = original {
            let consumed = directory(workspace, Some(team)).ok().is_some_and(|dir| {
                dir.recipient(&endpoint.agent).is_ok_and(|row| {
                    crate::provider::session::capture::recorded_user_turn(row, &self.provider, original, self.submitted_at_ms)
                })
            });
            if consumed { return Ok(("not_needed(consumed)", "native_user_turn")); }
        }
        if message.task_id.filter(|id| !id.is_empty()).is_some_and(|task| crate::inbox_store::recipient_result_after(
            workspace, team, &endpoint.agent, task, self.submitted_at_ms, deadline)) {
            return Ok(("not_needed(consumed)", "task_result"));
        }
        if Instant::now() >= deadline { return Ok(LATE); }
        // Use the socket observed at delivery, not the executor's default namespace.
        let socket = self.identity.split('|').nth(3).filter(|s| !s.is_empty()).unwrap_or(&endpoint.socket);
        let pane = &endpoint.pane_id;
        let verify = || {
            let live = pane_identity(socket, pane, deadline).map_err(|e| probe_error(&e))?;
            if live != self.identity || self.birth.is_none()
                || crate::lifecycle::carrier::birth_identity(self.pid) != self.birth { return Err((CHANGED, "identity_changed")); }
            let changed = (CHANGED, "registration_changed");
            let dir = directory(workspace, Some(team)).map_err(|_| changed)?;
            let row = dir.recipient(&endpoint.agent).map_err(|_| changed)?;
            let (current, legacy) = dir.resolved_endpoint(&endpoint.agent).map_err(|_| changed)?;
            if crate::lifecycle::carrier::pane_pid(row).is_some_and(|pid| pid != self.pid)
                || !legacy || !eligible(&endpoint.agent, row) || current.pane_id != *pane
                || current.socket != endpoint.socket || current.dialect != endpoint.dialect
                || row["pane_birth_identity"].as_str().zip(self.birth.as_deref())
                    .is_some_and(|(recorded, actual)| crate::lifecycle::carrier::pane_pid(row) == Some(self.pid) && recorded != actual)
            { return Err(changed); }
            verify_identity(socket, pane, &self.identity, Some(self.pid), deadline).map_err(|e| probe_error(&e))?;
            dir.verify_endpoint(&endpoint.agent, endpoint, deadline).map_err(|_| changed)
        };
        // input_lock_in retries WouldBlock up to the remainder of this ticket's window.
        let _guard = match input_lock_in(&self.lock_dir, &self.identity, pane, deadline) {
            Ok(guard) => guard,
            Err(e) if e.starts_with("input_contention_timeout") => return Ok(("unconfirmed(deadline)", "lock_busy")),
            Err(_) => return Ok((UNREADABLE, "input_lock_unavailable")),
        };
        if let Err(verdict) = verify() { return Ok(verdict); }
        let frame = match native_output(tmux(socket).args(["capture-pane", "-p", "-t", pane]), deadline) {
            Ok(frame) if frame.success => frame,
            Ok(_) => return Ok((UNREADABLE, "tmux_capture_failed")),
            Err(e) => return Ok(probe_error(&e)),
        };
        let (busy, input) = match current_input(&self.provider, &frame.stdout) {
            Ok(view) => view,
            Err(detail) => return Ok((UNREADABLE, detail)),
        };
        if fingerprint(&input) != message.fingerprint {
            if ["[Pasted ", "[Pasted: ", "[paste #", "^[[Pasted "].iter().any(|prefix| input.starts_with(prefix)) {
                return Ok(("unconfirmed(folded_paste)", "capsule_identity_unproven"));
            }
            if !input.contains('\n') { return Ok(("not_needed", "different_input")); }
            let Some(original) = original else { return Ok((UNREADABLE, "original_unavailable")); };
            if !matches_wrapped_rows(&input, original) { return Ok(("not_needed", "different_input")); }
        }
        // Only a positive, still-bound observation can authorize a key or an alert.
        if let Err(verdict) = verify() { return Ok(verdict); }
        if Instant::now() >= deadline { return Ok(LATE); }
        if busy { return Ok(("failed(busy)", "matching_input_busy")); }
        journal()?;
        if cancel_copy_mode(socket, pane, deadline).is_err() { return Ok(("failed(mode_cancel)", "mode_cancel_failed")); }
        let press = native_output(tmux(socket).args(["send-keys", "-t", pane, "Enter"]), deadline);
        if press.is_ok_and(|r| r.success) { Ok(("submitted", "enter_confirmed")) }
        else { Ok(("failed(interrupted)", "enter_unconfirmed")) }
    }
}

fn current_input(provider: &str, frame: &str) -> Result<(bool, String), &'static str> {
    match provider {
        "claude" => {
            if claude::interaction::surface(frame) == InputSurface::StartupRiskWarning { return Err("startup_prompt"); }
            claude::interaction::inspect_legacy_composer(frame).map(|(s, text)| (s == InputSurface::Busy, text))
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
