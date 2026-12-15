//! A private one-shot agenda ticket. Its key includes the committed inbox frame;
//! the submission sidecar, not a pane or an executor PID, owns the keypress intent.
use super::*;
use crate::direct_delivery::followup::{fingerprint, SubmittedMessage, Target, LATE};
use crate::inbox_store::RecordRef;
use sha2::{Digest, Sha256};

pub(super) const CAPABILITY: &str = "agenda-submit-followup-v1";
pub(super) fn is_ticket(id: &str) -> bool { id.starts_with("submit_") }

#[derive(Serialize, Deserialize)]
struct Followup {
    message_id: String,
    reference: RecordRef,
    target: Target,
    fingerprint: String,
}

impl Store {
    pub(crate) fn schedule_submit(&self, target: Target, text: &str, message_id: &str, reference: &RecordRef) -> Result<(), String> {
        let recipient = target.endpoint.agent.clone();
        let id = format!("submit_{:x}", Sha256::digest(format!("{recipient}\0{}", reference.token())));
        let created = DateTime::from_timestamp_millis(target.submitted_at_ms).ok_or("invalid submit timestamp")?;
        let ticket = Followup { message_id: message_id.into(), reference: reference.clone(), target, fingerprint: fingerprint(text) };
        let job = Job {
            v: 1, requires: vec![CAPABILITY.into()], id, workspace: self.workspace.to_string_lossy().into_owned(),
            team: self.team.clone(), text: recipient.clone(), trigger: "submit-followup".into(), created_at: created.to_rfc3339(),
            due_at: (created + Duration::seconds(90)).to_rfc3339(), interval_ms: None, occurrence: 0,
            status: "active".into(), result: None,
            extra: BTreeMap::from([("followup".into(), serde_json::to_value(ticket).map_err(|e| e.to_string())?)]),
        };
        let _activation = self.lock("activation")?;
        let path = reference.submission_path(&crate::inbox_store::root(&self.workspace, &recipient, Some(&self.team))?);
        let state = crate::direct_delivery::directory(&self.workspace, Some(&self.team))?.state;
        if state["status"] == "shutdown" || state["agents"][&recipient]["explicit_stop"] == true {
            return seat_store::write_json(&path, &json!({"v":1,"phase":"physical","rescue":"failed(stopped)","rescue_detail":"recipient_stopped"}), 4096);
        }
        // Holding activation closes both races: a newly spawned owner cannot
        // observe an empty queue, and the previous owner cannot retire under us.
        owned::activate(self)?;
        let _claim = self.lock(&job.id)?;
        self.write(&job)?;
        seat_store::write_json(&path, &json!({"v":1,"phase":"physical","rescue":"scheduled","rescue_detail":"awaiting_check"}), 4096)?;
        // If the executor hasn't bound its socket yet, its first scan sees this job.
        let _ = runtime::notify(self);
        Ok(())
    }

    // All writers after registration hold this ticket's lock. Duplicate sends
    // can only read the already-physical submission; they cannot reset its intent.
    pub(super) fn complete_submit(&self, job: &mut Job, stopped: bool) -> Result<Value, String> {
        let ticket: Followup = serde_json::from_value(job.extra.get("followup").ok_or("missing follow-up ticket")?.clone())
            .map_err(|e| e.to_string())?;
        let recipient = &ticket.target.endpoint.agent;
        if recipient != &job.text { return Err("follow-up recipient mismatch".into()); }
        let root = crate::inbox_store::root(&self.workspace, recipient, Some(&self.team))?;
        let path = ticket.reference.submission_path(&root);
        let mut side = seat_store::read_json(&path, 4096)?.ok_or("missing submission sidecar")?;
        if side["v"] != 1 || side["phase"] != "physical" { return Err("invalid follow-up submission".into()); }
        // A publisher can die between committing the ticket and projecting it
        // onto the already-physical sidecar. The owned ticket remains authoritative.
        let pi = ticket.target.pi_worker();
        if side["rescue"].is_null() || side["rescue"] == "scheduled" {
            let pressed = pi && side["pressed"] == true;
            let remaining = (job.due()? + Duration::seconds(30) - Utc::now()).to_std();
            let (verdict, detail) = if side["will_submit"] == true { ("failed(interrupted)", "journaled_intent") }
                else if stopped { ("failed(stopped)", "recipient_stopped") }
                else if let Ok(remaining) = remaining {
                    let deadline = std::time::Instant::now() + remaining.min(StdDuration::from_secs(30));
                    let record = crate::inbox_store::referenced(&root, &ticket.reference).ok();
                    let original = record.as_ref().and_then(|r| {
                        let origin = r["origin_workspace"].as_str().map(Path::new).zip(r["origin_team"].as_str());
                        let sender = super::super::send::sender_label(r["sender"].as_str()?, origin, &self.workspace, Some(&self.team));
                        Some(super::super::send::render(&sender, r["content"].as_str()?, &ticket.message_id, r["kind"] == "result"))
                    });
                    let message = SubmittedMessage { fingerprint: &ticket.fingerprint, rendered: original.as_deref(),
                        task_id: record.as_ref().and_then(|r| r["task_id"].as_str()), pressed };
                    let sample = if pi { deadline.min(std::time::Instant::now() + StdDuration::from_secs(1)) } else { deadline };
                    let outcome = ticket.target.check(&self.workspace, &self.team, message, sample, || {
                        side["will_submit"] = json!(true);
                        seat_store::write_json(&path, &side, 4096)
                    })?;
                    // Keep the original due time and release both locks between
                    // samples. Once journaled, no observation can authorize a second key.
                    if pi {
                        let left = deadline.saturating_duration_since(std::time::Instant::now());
                        if outcome.0 == "submitted" {
                            side["pressed"] = json!(true);
                            side.as_object_mut().unwrap().remove("will_submit");
                            seat_store::write_json(&path, &side, 4096)?;
                            return Ok(json!({"recheck_ms":250}));
                        }
                        if matches!(outcome.0, "unconfirmed(surface_unreadable)" | "unconfirmed(deadline)" | "unconfirmed(pending)")
                            && left > StdDuration::from_millis(500) {
                            let delay = (left.as_millis() - 400).min(2000);
                            return Ok(json!({"recheck_ms":delay}));
                        }
                    }
                    if pressed && outcome.1 == "original_still_in_editor" {
                        ("failed(still_pending)", outcome.1)
                    } else if pressed && (outcome.0 == "not_needed(consumed)" || outcome.1 == "empty_editor") {
                        ("submitted", outcome.1)
                    } else { outcome }
                } else { LATE };
            side["rescue"] = json!(verdict);
            side["rescue_detail"] = json!(detail);
            side.as_object_mut().unwrap().remove("will_submit");
            if verdict != "failed(still_pending)" { side.as_object_mut().unwrap().remove("pressed"); }
            seat_store::write_json(&path, &side, 4096)?;
        }
        let verdict = side["rescue"].as_str().ok_or("missing follow-up verdict")?;
        if let Some(reason) = verdict.strip_prefix("failed(").and_then(|r| r.strip_suffix(')')).filter(|r| {
            if pi { *r == "still_pending" && side["pressed"] == true && side["rescue_detail"] == "original_still_in_editor" }
            else { matches!(*r, "busy" | "mode_cancel" | "interrupted") }
        }) {
            // Stable across a runner crash between durable notice and ticket retirement.
            let notice_id = format!("followup-notice:{}", job.id);
            super::super::send::notify_followup(&self.workspace, &self.team, &notice_id,
                &format!("rescue failed for {recipient} message {}: {reason}", ticket.message_id))?;
        }
        job.status = if verdict.starts_with("failed(") { "failed" } else { "done" }.into();
        job.result = Some(json!({"rescue":verdict}));
        self.archive(job)?;
        Ok(json!({"rescue":verdict}))
    }

    pub(crate) fn stop_submits(workspace: &Path, team: &str, recipient: Option<&str>) -> Result<Lock, String> {
        let store = Self::submits(workspace, team)?;
        // Keep publication fenced until the stop caller has committed its state.
        let activation = store.lock("activation")?;
        for (id, job) in store.entries()? {
            if !is_ticket(&id) { continue; }
            let job = job?;
            if recipient.is_some_and(|r| r != job.text) { continue; }
            let _claim = store.lock(&id)?;
            if let Some(mut job) = store.read(&id)? {
                store.complete_submit(&mut job, true)?;
            }
        }
        if store.entries()?.is_empty() { owned::retire(&store)?; }
        Ok(activation)
    }
}
