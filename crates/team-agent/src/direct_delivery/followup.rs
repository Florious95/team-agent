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

impl Target {
    pub(super) fn at_submit(endpoint: &Endpoint, info: &Value, identity: String, expected_pid: Option<u32>) -> Self {
        let pid = expected_pid.or_else(|| identity.split('|').nth(1)?.parse().ok()).unwrap_or(0);
        let birth = crate::lifecycle::carrier::birth_identity(pid);
        Self { endpoint: endpoint.clone(), identity, pid, birth, lock_dir: std::env::temp_dir(), submitted_at_ms: chrono::Utc::now().timestamp_millis(),
            provider: canonical_dialect(info["provider"].as_str().unwrap_or(&endpoint.dialect)) }
    }

    pub(crate) fn check(&self, workspace: &Path, team: &str, fingerprint_expected: &str,
        original_paste: impl FnOnce() -> Option<String>, deadline: Instant, journal: impl FnOnce() -> Result<(), String>,
    ) -> Result<&'static str, &'static str> {
        let endpoint = &self.endpoint;
        // Use the socket actually observed at delivery, not a default tmux namespace
        // inherited by the OS-supervised runner.
        let socket = self.identity.split('|').nth(3).filter(|s| !s.is_empty()).unwrap_or(&endpoint.socket);
        let pane = &endpoint.pane_id;
        let verify = || {
            let live = pane_identity(socket, pane, deadline)
                .map_err(|e| if e.starts_with("pane_gone") || e == "recipient_provider_exited" { "pane_gone" } else { "surface_unreadable" })?;
            if live != self.identity || self.birth.is_none()
                || crate::lifecycle::carrier::birth_identity(self.pid) != self.birth { return Err("carrier_changed"); }
            let dir = directory(workspace, Some(team)).map_err(|_| "carrier_changed")?;
            let row = dir.recipient(&endpoint.agent).map_err(|_| "carrier_changed")?;
            let (current, legacy) = dir.resolved_endpoint(&endpoint.agent).map_err(|_| "carrier_changed")?;
            if crate::lifecycle::carrier::pane_pid(row).is_some_and(|pid| pid != self.pid) {
                return Err("carrier_changed");
            }
            if !legacy || !eligible(&endpoint.agent, row) || current.pane_id != *pane
                || current.socket != endpoint.socket || current.dialect != endpoint.dialect
                || row["pane_birth_identity"].as_str().zip(self.birth.as_deref())
                    .is_some_and(|(recorded, actual)| crate::lifecycle::carrier::pane_pid(row) == Some(self.pid) && recorded != actual)
            { return Err("carrier_changed"); }
            verify_identity(socket, pane, &self.identity, Some(self.pid), deadline).map_err(|_| "carrier_changed")?;
            dir.verify_endpoint(&endpoint.agent, endpoint, deadline).map_err(|_| "carrier_changed")
        };
        let _guard = input_lock_in(&self.lock_dir, &self.identity, pane, deadline).map_err(|_| "deadline")?;
        verify()?;
        let frame = native_output(tmux(socket).args(["capture-pane", "-p", "-J", "-t", pane]), deadline)
            .map_err(|_| "surface_unreadable")?;
        if !frame.success { return Err("surface_unreadable"); }
        let (busy, input) = current_input(&self.provider, &frame.stdout).ok_or("surface_unreadable")?;
        let input = input.ok_or(if busy { "busy" } else { "surface_unreadable" })?;
        if fingerprint(&input) != fingerprint_expected {
            // A folded paste hides its text. Capsule shape/count is not identity.
            if input.starts_with("[Pasted ") || input.starts_with("[paste #") {
                return Err(if busy { "busy" } else { "surface_unreadable" });
            }
            if !matches!(self.provider.as_str(), "pi" | "claude") || !input.contains('\n') {
                return Ok("not_needed");
            }
            let paste = original_paste().filter(|text| fingerprint(text) == fingerprint_expected)
                .ok_or("surface_unreadable")?;
            if !matches_wrapped_rows(&input, &paste) { return Ok("not_needed"); }
        }
        if busy { return Err("busy"); }
        verify()?;
        cancel_copy_mode(socket, pane, deadline).map_err(|_| "surface_unreadable")?;
        if Instant::now() >= deadline { return Err("deadline"); }
        journal().map_err(|_| "interrupted")?;
        let result = native_output(tmux(socket).args(["send-keys", "-t", pane, "Enter"]), deadline)
            .map_err(|_| "interrupted")?;
        if result.success { Ok("submitted") } else { Err("interrupted") }
    }
}

fn current_input(provider: &str, frame: &str) -> Option<(bool, Option<String>)> {
    match provider {
        "claude" => {
            if claude::interaction::surface(frame) == InputSurface::StartupRiskWarning { return None; }
            claude::interaction::inspect_legacy_composer(frame).map(|(s, text)| (s == InputSurface::Busy, text))
        }
        "pi" => pi::interaction::complete_composer_status(frame),
        "codex" => codex::interaction::composer_status(frame),
        "cursor" => cursor::interaction::composer_status(frame),
        "grok" => grok_build::interaction::composer_status(frame),
        "kiro" | "kiro-cli" => return team_agent_contract::kiro::interaction::composer_status(frame),
        _ => None,
    }.map(|(busy, text)| (busy, Some(text)))
}
