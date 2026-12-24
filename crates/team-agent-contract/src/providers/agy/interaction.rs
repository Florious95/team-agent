//! Interpret only the current ruled editor and this attempt's before/after frames.
//! The executor owns all keys. The footer below the editor is the only H4 source.
use super::{server_name, AgyAdapter, ID, UNVERIFIED};
use crate::contract::{delivery::*, hooks::*, probe::*, session::*, types::*};
use crate::host::{digest, digest_hex};
use crate::runtime::delivery::{ControlDefinition, ControlInputMode, ControlKind};
use std::time::Duration;

pub const PROFILE: &str = "agy-tui-v1";
pub const POLICY_RECIPE: &str = "agy-tui-v1/r2:public-entry+observed-antigravity;ruled-composer;owned-status-row;agent+model+trust-warnings:no-keys;paste-bracketed;enter-once;retry-never;queue-none;folded:line-count|inline:first-line|scroll:visible-body-suffix+exact-final-token;attempt+new-history+empty-composer;exit:direct+/exit;capture100ms;stable200ms;paste-floor100ms;deadline30s";
pub const POLICY: Digest = Digest([
    214, 172, 27, 207, 137, 138, 41, 75, 23, 155, 14, 53, 92, 110, 21, 156, 204, 242, 204, 241,
    119, 241, 167, 57, 106, 122, 66, 95, 94, 167, 186, 147,
]);
pub static PROFILES: &[InputProfile] = &[InputProfile {
    id: PROFILE,
    identity: ProfileIdentity::RuntimeCaptured,
    harness: "agy",
    ui: "tui",
    platform: Platform::MacOs,
    policy_sha256: POLICY,
    operations: &[
        Operation::FirstBusiness,
        Operation::OrdinarySend,
        Operation::Stop,
    ],
    channel: Channel::Tmux,
    policy: Support::Supported(SubmitPolicy {
        paste_mode: PasteMode::Bracketed,
        payload_trailer: PayloadTrailer::None,
        initial_submit: PhysicalKey::Enter,
        confirmation_steps: &[],
        retry_budget: RetryBudget::Never,
        queue_flush: &[],
        max_submit_keys: 1,
        timing: InputTiming {
            capture_interval: Duration::from_millis(100),
            stable_window: Duration::from_millis(200),
            paste_to_submit_floor: Duration::from_millis(100),
            deadline: Duration::from_secs(30),
        },
    }),
}];
pub static CONTROLS: &[ControlDefinition] = &[ControlDefinition {
    profile_id: PROFILE,
    policy_sha256: POLICY,
    operation: Operation::Stop,
    kind: ControlKind::Exit,
    command: "/exit",
    input_mode: ControlInputMode::DirectTyping,
}];

struct Screen<'a> {
    history: &'a [&'a str],
    risk: Option<&'static str>,
    input: &'a str,
    rest: &'a [&'a str],
    single: bool,
    footer: &'a [&'a str],
}
fn screen<'a>(rows: &'a [&'a str]) -> Option<Screen<'a>> {
    let mut rules = rows
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, line)| !line.is_empty() && line.chars().all(|c| c == '─'));
    let (bottom, rule) = rules.next()?;
    let (top, _) = rules.next()?;
    let (row, rest) = rows[top + 1..bottom].split_first()?;
    let first = if *row == ">" {
        ""
    } else {
        row.strip_prefix("> ")?
    };
    let single = rest.iter().all(|row| row.is_empty());
    const AUTO: &str = "Auto mode: edits & safe commands auto-approved (shift+tab to cycle)";
    let clipped = rest.is_empty()
        && first.strip_suffix("...").is_some_and(|prefix| {
            !prefix.is_empty() && prefix != AUTO && AUTO.starts_with(prefix)
        })
        && row.chars().count() + 1 == rule.chars().count();
    let input = if clipped || (single && first.ends_with("(shift+tab to cycle)")) {
        ""
    } else {
        first
    };
    Some(Screen {
        history: &rows[..top],
        risk: risk(&rows[..top]),
        input,
        rest,
        single,
        footer: &rows[bottom + 1..],
    })
}
fn risk(history: &[&str]) -> Option<&'static str> {
    if history.iter().any(|s| s.trim() == "⚠ Agent Not Found") {
        return Some("agy-owned-agent-not-found");
    }
    if history.windows(2).any(|rows| {
        rows[0].trim() == "⚠ Warning" && rows[1].contains("is not recognized as a known model")
    }) {
        return Some("agy-model-not-applied");
    }
    if history
        .iter()
        .any(|s| s.contains("Do you trust the contents of this project?"))
        && history
            .iter()
            .any(|s| s.contains("Yes, I trust this folder"))
    {
        return Some("agy-trust-modal-unexpected");
    }
    None
}
fn busy(line: &str) -> bool {
    let mut chars = line.chars();
    chars
        .next()
        .is_some_and(|c| !c.is_ascii() && !c.is_whitespace())
        && chars
            .as_str()
            .strip_prefix("  ")
            .is_some_and(|s| !s.starts_with(' ') && s.contains("..."))
}
impl Screen<'_> {
    // In a scrolled editor the arrow replaces the protocol header. Match
    // every visible body row backwards, allowing the TUI to wrap a line.
    fn scrolled_paste(&self, token: &str, mut body: &str) -> bool {
        let Some(count) = self
            .input
            .strip_prefix("↑ ")
            .and_then(|s| s.strip_suffix(" more lines"))
        else {
            return false;
        };
        if count.starts_with(['0', '+']) || count.parse::<usize>().is_err() {
            return false;
        }
        let mut rows = self
            .rest
            .iter()
            .rev()
            .map(|row| row.trim())
            .filter(|row| !row.is_empty());
        if rows.next() != Some(token) {
            return false;
        }
        let mut matched = false;
        for row in rows {
            let Some(prefix) = body.trim_end().strip_suffix(row) else {
                return false;
            };
            body = prefix;
            matched = true;
        }
        matched
    }

    fn surface(&self) -> InputSurface {
        if self.risk.is_some() {
            return InputSurface::StartupRiskWarning;
        }
        if !self.input.is_empty() || !self.single {
            return InputSurface::ComposerContainsPaste;
        }
        if self.history.last().is_some_and(|line| busy(line)) {
            InputSurface::Busy
        } else {
            InputSurface::ComposerReady
        }
    }
}
pub fn surface(text: &str) -> InputSurface {
    let rows: Vec<_> = text.lines().map(str::trim_end).collect();
    screen(&rows).map_or(InputSurface::ShellOrUnknown, |s| s.surface())
}

pub(super) fn uuid(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(i, b)| {
            if [8, 13, 18, 23].contains(&i) {
                b == b'-'
            } else {
                b.is_ascii_digit() || (b'a'..=b'f').contains(&b)
            }
        })
}
pub fn session_id(text: &str, server_name: &str) -> Result<NativeSessionId, ContractError> {
    let invalid = ContractError::Invalid("agy session status row");
    let rows: Vec<_> = text.lines().map(str::trim_end).collect();
    let view = screen(&rows).ok_or(PENDING_NATIVE_SESSION)?;
    if let Some(code) = view.risk {
        return Err(ContractError::Invalid(code));
    }
    let mut footer = view.footer.iter().rev().filter(|row| !row.is_empty());
    let (server, value) = footer
        .next()
        .and_then(|line| line.strip_prefix("team-agent-seat "))
        .and_then(|row| row.split_once(" session="))
        .ok_or(PENDING_NATIVE_SESSION)?;
    if server_name.is_empty()
        || server != server_name
        || footer.any(|row| row.starts_with("team-agent-seat "))
    {
        return Err(invalid);
    }
    if value.is_empty() {
        return Err(PENDING_NATIVE_SESSION);
    }
    if !uuid(value) {
        return Err(invalid);
    }
    NativeSessionId::new(value)
}

fn baseline(frame: &CaptureFrame) -> Option<&CaptureBaseline> {
    let before = frame.baseline.as_ref()?;
    let old = &before.scope;
    let now = &frame.scope;
    (old.identity == now.identity
        && old.endpoint == now.endpoint
        && old.pane == now.pane
        && old.binding == now.binding
        && old.session == now.session
        && old.sequence < now.sequence
        && old.observed_at <= now.observed_at
        && frame.attempt.is_some())
    .then_some(before)
}

const FOLDED: &str = "agy-owned-folded-v1:";
const INLINE: &str = "agy-owned-inline-v1:";

fn fold_matches(input: &str, lines: usize) -> bool {
    let Some((n, count)) = input
        .strip_prefix("[Pasted text #")
        .and_then(|s| s.strip_suffix(" lines]"))
        .and_then(|s| s.split_once(" +"))
    else {
        return false;
    };
    !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) && count == lines.to_string()
}
fn visible(line: &str, expected: &str) -> bool {
    let prefix = line.trim_end_matches('…').trim_end();
    !prefix.is_empty() && expected.starts_with(prefix)
}

// A header can recur on consecutive sends. Count entries, not matching text
// anywhere in the pane. A newly visible token also works when scrolling has
// pushed an older identical title off the screen.
fn new_turn(before: &[&str], now: &[&str], first: &str, token: &str, body: Option<&str>) -> bool {
    if now.iter().any(|line| {
        line.strip_prefix("> ")
            .is_some_and(|title| title.contains(token))
    }) {
        return true;
    }
    let turns = |history: &[&str], require_body: bool| {
        history
            .iter()
            .enumerate()
            .filter(|(i, line)| {
                line.strip_prefix("> ")
                    .is_some_and(|title| visible(title, first))
                    && (!require_body
                        || body
                            .zip(history.get(i + 1))
                            .is_some_and(|(expected, row)| visible(row.trim(), expected)))
            })
            .count()
    };
    turns(now, false) > turns(before, false) || turns(now, true) > turns(before, true)
}

fn correlate(
    frame: &CaptureFrame,
    view: &Screen<'_>,
    observation: &mut InteractionObservation,
    body: Option<&str>,
) {
    let Some(before) = baseline(frame) else {
        return;
    };
    let rows: Vec<_> = before.text.lines().map(str::trim_end).collect();
    let Some(prior) = screen(&rows) else { return };
    if !matches!(
        prior.surface(),
        InputSurface::ComposerReady | InputSurface::Busy
    ) {
        return;
    }
    if frame.operation == Operation::Stop {
        if frame.after_step == Some(StepKind::Paste)
            && frame.message.is_none()
            && view.single
            && view.input == "/exit"
        {
            observation.paste_latch = PasteLatch::Seen {
                native_identity: "/exit".into(),
            };
            observation.current_attempt = frame.attempt.clone();
        }
        return;
    }
    if !matches!(
        frame.operation,
        Operation::FirstBusiness | Operation::OrdinarySend
    ) {
        return;
    }
    let (Some(input), Some(message)) = (&frame.input, &frame.message) else {
        return;
    };
    let token = format!("[team-agent-token:{}]", message.as_str());
    if before.text.contains(&token) || input.first_line.is_empty() {
        return;
    }
    let scope = &frame.scope;
    let Ok(context) = serde_json::to_vec(&(
        &scope.identity,
        &scope.endpoint,
        &scope.pane,
        &scope.binding,
        &scope.session,
        message,
        &frame.attempt,
        frame.operation == Operation::FirstBusiness,
        input.sha256,
        input.bytes,
        input.lines,
        &input.first_line,
    )) else {
        return;
    };
    let key = digest_hex(digest(&context));
    match frame.after_step {
        Some(StepKind::Paste) if observation.surface == InputSurface::ComposerContainsPaste => {
            let prefix = if view.single
                && fold_matches(view.input, input.lines)
                && !before.text.contains(view.input)
            {
                FOLDED
            } else if visible(view.input, &input.first_line)
                || body.is_some_and(|body| view.scrolled_paste(&token, body))
            {
                INLINE
            } else {
                return;
            };
            let native_identity = format!("{prefix}{key}");
            if !matches!(frame.paste_latch, PasteLatch::NeverSeen)
                && !matches!(&frame.paste_latch, PasteLatch::Seen { native_identity: prior } if prior == &native_identity)
            {
                return;
            }
            if prefix == FOLDED {
                observation.predicate = Some(native_identity.clone());
            }
            observation.paste_latch = PasteLatch::Seen { native_identity };
        }
        Some(StepKind::InitialSubmit)
            if matches!(
                observation.surface,
                InputSurface::ComposerReady | InputSurface::Busy
            ) =>
        {
            let PasteLatch::Seen { native_identity } = &frame.paste_latch else {
                return;
            };
            if native_identity
                .strip_prefix(FOLDED)
                .or_else(|| native_identity.strip_prefix(INLINE))
                != Some(key.as_str())
            {
                return;
            }
            if !new_turn(prior.history, view.history, &input.first_line, &token, body) {
                return;
            }
            observation.surface = InputSurface::NativeAccepted;
            observation.paste_latch = PasteLatch::Gone {
                native_identity: native_identity.clone(),
            };
        }
        _ => return,
    }
    observation.current_attempt = frame.attempt.clone();
    observation.current_message = frame.message.clone();
}

impl InteractionHook for AgyAdapter {
    fn defers_mcp_until_first_input(&self) -> bool {
        true
    }

    fn interpret(&self, frame: &CaptureFrame) -> InteractionObservation {
        self.interpret_with_body(frame, None)
    }
    fn interpret_with_body(
        &self,
        frame: &CaptureFrame,
        body: Option<&str>,
    ) -> InteractionObservation {
        let mut observation = InteractionObservation {
            scope: frame.scope.clone(),
            surface: InputSurface::ShellOrUnknown,
            predicate: None,
            current_message: None,
            current_attempt: None,
            paste_latch: frame.paste_latch.clone(),
            control_paste: None,
        };
        if frame.profile_id != PROFILE {
            return observation;
        }
        let rows: Vec<_> = frame.text.lines().map(str::trim_end).collect();
        let Some(view) = screen(&rows) else {
            return observation;
        };
        observation.surface = view.surface();
        if observation.surface == InputSurface::StartupRiskWarning {
            observation.predicate = view.risk.map(str::to_owned);
        } else {
            correlate(frame, &view, &mut observation, body);
        }
        observation
    }
}

impl SessionHook for AgyAdapter {
    fn bind(&self, evidence: &ScopedSessionEvidence) -> Result<ResumeBinding, ContractError> {
        if evidence.provider.as_str() != ID
            || !PROFILES[0].matches_native(&evidence.native)
            || evidence.origin != CaptureOrigin::CurrentNativeSession
            || evidence.evidence_sha256 != digest(&evidence.record)
        {
            return Err(ContractError::Mismatch("agy session provenance"));
        }
        let text = std::str::from_utf8(&evidence.record)
            .map_err(|_| ContractError::Invalid("agy session UTF-8"))?;
        let native_session = session_id(text, &server_name(&evidence.scope.identity))?;
        if evidence
            .scope
            .session
            .as_ref()
            .is_some_and(|id| id != &native_session)
        {
            return Err(ContractError::Mismatch("agy session status row"));
        }
        Ok(ResumeBinding {
            provider: evidence.provider.clone(),
            native_session,
            storage: SessionStorage::Local,
            cwd: evidence.cwd.clone(),
            native: evidence.native.clone(),
            source: evidence.scope.identity.clone(),
            origin: evidence.origin,
            evidence_kind: evidence.evidence_kind,
            evidence_sha256: evidence.evidence_sha256,
            backing: None,
        })
    }
}
impl SemanticReader for AgyAdapter {
    fn read(&self, record: &NativeRecord) -> Probe<SemanticEvidence> {
        let outcome = if record.kind == NativeRecordKind::Surface {
            match std::str::from_utf8(&record.bytes).ok().map(surface) {
                Some(InputSurface::Busy) => ProbeOutcome::Observed(SemanticEvidence::Busy),
                Some(InputSurface::ComposerReady) => ProbeOutcome::Observed(SemanticEvidence::Idle),
                _ => ProbeOutcome::Unknown(UNVERIFIED),
            }
        } else {
            ProbeOutcome::Unknown(UNVERIFIED)
        };
        Probe {
            scope: record.scope.clone(),
            outcome,
        }
    }
}
