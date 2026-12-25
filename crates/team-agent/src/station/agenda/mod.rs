//! C5: durable, team-scoped jobs. Readers never create files or open SQLite.
//! The runner owns only outstanding work and exits after sixty idle seconds.
mod runtime;
mod followup;
mod owned;
pub use owned::{run_submit_owner, run_submit_executor};
pub(crate) use owned::registered_submit_runtime;
#[cfg(unix)]
mod wait;
mod supervisor;

use super::{codec, seat_store};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::time::Duration as StdDuration;

pub use runtime::run;
const REMINDER: &str = "agenda-reminder-v1";
const CAPABILITIES: &[&str] = &[REMINDER, followup::CAPABILITY];
const MAX_JOB_BYTES: u64 = 128 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Job {
    pub v: u8,
    pub requires: Vec<String>,
    pub id: String,
    pub workspace: String,
    pub team: String,
    pub text: String,
    pub trigger: String,
    pub created_at: String,
    pub due_at: String,
    pub interval_ms: Option<i64>,
    pub occurrence: u64,
    pub status: String,
    pub result: Option<Value>,
    #[serde(flatten)]
    extra: BTreeMap<String, Value>,
}
impl Job {
    fn due(&self) -> Result<DateTime<Utc>, String> {
        DateTime::parse_from_rfc3339(&self.due_at)
            .map(|time| time.with_timezone(&Utc))
            .map_err(|e| e.to_string())
    }
    fn view(&self) -> Value {
        json!({"id":self.id,"trigger":self.trigger,"text":self.text,
            "status":self.status,"due_at":self.due_at,"occurrence":self.occurrence,
            "result":self.result})
    }
}

type Entries = Vec<(String, Result<Job, String>)>;

#[derive(Clone)]
pub struct Store {
    pub(crate) workspace: PathBuf,
    pub(crate) team: String,
    pub(crate) root: PathBuf,
}
impl Store {
    pub fn new(workspace: &Path, team: &str) -> Result<Self, String> {
        let component = seat_store::component(team)?;
        let workspace = fs::canonicalize(workspace).map_err(|e| e.to_string())?;
        let root = workspace.join(".team/agenda").join(component);
        Ok(Self {
            workspace,
            team: team.into(),
            root,
        })
    }
    pub(crate) fn submits(workspace: &Path, team: &str) -> Result<Self, String> {
        let mut store = Self::new(workspace, team)?;
        store.root = store.workspace.join(".team/submit-followups").join(seat_store::component(team)?);
        Ok(store)
    }

    fn path(&self, id: &str) -> Result<PathBuf, String> {
        seat_store::component(id)?;
        if !id.starts_with("sched_") && !followup::is_ticket(id) {
            return Err("invalid schedule id".into());
        }
        Ok(self.root.join("jobs").join(format!("{id}.json")))
    }
    fn read(&self, id: &str) -> Result<Option<Job>, String> {
        self.read_path(id, &self.path(id)?)
    }
    fn read_path(&self, id: &str, path: &Path) -> Result<Option<Job>, String> {
        seat_store::read_json(path, MAX_JOB_BYTES)?
            .map(|value| self.decode(id, value))
            .transpose()
    }
    fn decode(&self, id: &str, value: Value) -> Result<Job, String> {
        codec::authorize_mutation(&value, CAPABILITIES)?;
        let job: Job = serde_json::from_value(value).map_err(|e| e.to_string())?;
        if job.id != id || job.team != self.team || Path::new(&job.workspace) != self.workspace {
            return Err("agenda_scope_mismatch".into());
        }
        if !matches!(
            job.status.as_str(),
            "active" | "running" | "done" | "cancelled" | "failed"
        ) {
            return Err("unsupported agenda status".into());
        }
        if job.requires.iter().any(|r| r == followup::CAPABILITY) != followup::is_ticket(id) {
            return Err("agenda capability mismatch".into());
        }
        if job.text.trim().is_empty() || job.text.len() > 64 * 1024 {
            return Err("invalid reminder text".into());
        }
        if job
            .interval_ms
            .is_some_and(|ms| ms <= 0 || Duration::try_milliseconds(ms).is_none())
        {
            return Err("invalid recurring interval".into());
        }
        job.due()?;
        Ok(job)
    }
    fn write(&self, job: &Job) -> Result<(), String> {
        Self::write_path(job, &self.path(&job.id)?)
    }
    fn write_path(job: &Job, path: &Path) -> Result<(), String> {
        seat_store::write_json(
            path,
            &serde_json::to_value(job).map_err(|e| e.to_string())?,
            MAX_JOB_BYTES,
        )
    }
    fn lock_file(&self, key: &str) -> Result<std::fs::File, String> {
        seat_store::component(key)?;
        let path = if key == "activation" {
            supervisor::activation_lock_path(self)?
        } else {
            let dir = self.root.join("locks");
            seat_store::private_dir(&dir)?;
            dir.join(format!("{key}.lock"))
        };
        seat_store::open_file(&path, false)
    }

    fn lock_for(&self, key: &str, timeout: StdDuration) -> Result<Option<Lock>, String> {
        let file = self.lock_file(key)?;
        let deadline = std::time::Instant::now() + timeout;
        while !crate::platform::file_lock::try_lock_once_nonblocking(&file)
            .map_err(|e| e.to_string())?
        {
            if std::time::Instant::now() >= deadline {
                return Ok(None);
            }
            std::thread::sleep(StdDuration::from_millis(10));
        }
        let lock = Lock(file);
        #[cfg(unix)]
        if key == "activation" {
            use std::os::unix::fs::MetadataExt;
            // Reuse an unlocked inode. Unlinking it could split the critical
            // section with a producer already waiting on the old descriptor.
            let held = lock.0.metadata().map_err(|e| e.to_string())?;
            let entry = fs::symlink_metadata(supervisor::activation_lock_path(self)?)
                .map_err(|e| e.to_string())?;
            if !entry.is_file()
                || entry.uid() != supervisor::user_id()
                || entry.nlink() != 1
                || (held.dev(), held.ino()) != (entry.dev(), entry.ino())
            {
                return Err("agenda activation lock is not the owned file".into());
            }
        }
        Ok(Some(lock))
    }

    pub(crate) fn lock(&self, key: &str) -> Result<Lock, String> {
        let timeout = if key == "runner" {
            StdDuration::ZERO
        } else {
            StdDuration::from_secs(10)
        };
        self.lock_for(key, timeout)?
            .ok_or_else(|| "agenda_lock_busy".into())
    }

    pub(crate) fn try_activation_lock(&self) -> Result<Option<Lock>, String> {
        self.lock_for("activation", StdDuration::ZERO)
    }
    pub(crate) fn acknowledge(&self, id: &str) -> Result<(), String> {
        self.path(id)?;
        if self.read(id)?.is_some()
            || self
                .read_path(id, &self.root.join("done").join(format!("{id}.json")))?
                .is_some()
        {
            Ok(())
        } else {
            Err("agenda job not found".into())
        }
    }
    pub(crate) fn recover_interrupted(&self, id: &str) -> Result<Job, String> {
        let _lock = self.lock_for(id, StdDuration::ZERO)?
            .ok_or("agenda_lock_busy")?;
        let mut job = self.read(id)?.ok_or("interrupted job disappeared")?;
        if job.status != "running" {
            return Ok(job);
        }
        job.result = Some(
            json!({"ok":false,"submission":"unknown","error":"executor interrupted; occurrence was not replayed"}),
        );
        if let Some(ms) = job.interval_ms {
            let interval = Duration::try_milliseconds(ms).ok_or("invalid interval")?;
            job.due_at = Utc::now()
                .checked_add_signed(interval)
                .ok_or("interval overflow")?
                .to_rfc3339();
            job.occurrence = job.occurrence.checked_add(1).ok_or("occurrence overflow")?;
            job.status = "active".into();
            self.write(&job)?;
        } else {
            job.status = "failed".into();
            self.archive(&job)?;
        }
        Ok(job)
    }
    fn archive(&self, job: &Job) -> Result<(), String> {
        let jobs = self.root.join("jobs");
        let active = self.path(&job.id)?;
        let done = self.root.join("done");
        let target = done.join(format!("{}.json", job.id));
        if job.status == "cancelled" {
            // Under the job lock, stage outside the *.json scan. Keep the original
            // reminder intact until the archive has been published and synced.
            seat_store::private_dir(&done)?;
            let staged = jobs.join(format!(".cancel-{}.tmp", seat_store::random_instance()?));
            Self::write_path(job, &staged)
                .and_then(|()| fs::rename(&staged, &target).map_err(|e| e.to_string()))
                .inspect_err(|_| { let _ = fs::remove_file(&staged); })?;
            seat_store::sync_directory(&done)
                .and_then(|()| fs::remove_file(active).map_err(|e| e.to_string()))
                .inspect_err(|_| { let _ = fs::remove_file(&target); })?;
        } else {
            // Completed executions must not become runnable again if archival fails.
            Self::write_path(job, &active)?;
            seat_store::private_dir(&done)?;
            fs::rename(active, target).map_err(|e| e.to_string())?;
            seat_store::sync_directory(&done)?;
        }
        seat_store::sync_directory(&jobs)
    }
    pub(crate) fn entries(&self) -> Result<Entries, String> {
        self.scan().map(|(jobs, _)| jobs)
    }
    // An invalid envelope is inert. An I/O failure leaves the queue unknown
    // and must not let the runner retire or wait indefinitely for a producer.
    fn scan(&self) -> Result<(Entries, bool), String> {
        let entries = match fs::read_dir(self.root.join("jobs")) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((Vec::new(), false)),
            Err(e) => return Err(e.to_string()),
        };
        let mut jobs = Vec::new();
        let mut unavailable = false;
        for entry in entries {
            let entry = entry.map_err(|e| e.to_string())?;
            let name = entry.file_name();
            let Some(id) = name.to_str().and_then(|s| s.strip_suffix(".json")) else {
                continue;
            };
            let result = self.path(id).and_then(|path| {
                let value = seat_store::read_json_io(&path, MAX_JOB_BYTES).map_err(|error| {
                    unavailable |= error.kind() != std::io::ErrorKind::InvalidData;
                    error.to_string()
                })?;
                self.decode(id, value.ok_or("job disappeared")?)
            });
            jobs.push((id.to_owned(), result));
        }
        jobs.sort_by(|a, b| a.0.cmp(&b.0));
        Ok((jobs, unavailable))
    }
    pub fn list(&self) -> Result<Vec<Value>, String> {
        Ok(self
            .entries()?
            .into_iter()
            .filter(|(id, _)| !followup::is_ticket(id))
            .map(|(id, result)| match result {
                Ok(job) => job.view(),
                Err(error) => json!({"id":id,"status":"unreadable","error":error}),
            })
            .collect())
    }
    pub fn add(&self, text: &str, raw_duration: &str, recurring: bool) -> Result<Value, String> {
        use runtime::WakeError;

        if text.trim().is_empty() || text.len() > 64 * 1024 {
            return Err("invalid reminder text".into());
        }
        let interval = parse_duration(raw_duration)?;
        let now = Utc::now();
        let due = now
            .checked_add_signed(interval)
            .ok_or("duration exceeds supported date range")?;
        let job = Job {
            v: 1,
            requires: vec![REMINDER.into()],
            id: format!("sched_{}", seat_store::random_instance()?),
            workspace: self.workspace.to_string_lossy().into_owned(),
            team: self.team.clone(),
            text: text.into(),
            trigger: format!("{} {raw_duration}", if recurring { "every" } else { "in" }),
            created_at: now.to_rfc3339(),
            due_at: due.to_rfc3339(),
            interval_ms: recurring.then_some(interval.num_milliseconds()),
            occurrence: 0,
            status: "active".into(),
            result: None,
            extra: BTreeMap::new(),
        };
        // The activation entity serializes the last-job exit/new-job publication race.
        let _activation = self.lock("activation")?;
        if !self.workspace.is_dir() {
            return Err("agenda workspace disappeared before publication".into());
        }
        self.write(&job)?;
        supervisor::mark_pending(self)?;
        let activation = supervisor::activate(self)
            .map_err(WakeError::Failed)
            .and_then(|()| {
                runtime::wake(self, Some(&job.id)).inspect_err(|error| {
                    // A runner that answered may still be delivering another reminder.
                    if !matches!(error, WakeError::Refused(_)) {
                        let _ = supervisor::retire(self);
                    }
                })
            });
        let mut receipt = job.view();
        receipt["stored"] = json!(true);
        match activation {
            Ok(()) => {
                receipt["ok"] = json!(true);
                receipt["activation"] = json!("supervised");
            }
            Err(error) => {
                receipt["ok"] = json!(false);
                receipt["activation"] = json!("inactive");
                match error {
                    WakeError::Failed(reason) | WakeError::Refused(reason) => {
                        receipt["error"] = json!(reason);
                    }
                    WakeError::Unanswered => {
                        receipt["error"] = json!("agenda activation was not acknowledged");
                        let privacy = if cfg!(target_os = "macos") {
                            "macOS may be waiting for you to allow access to this workspace folder. \
                             Allow it when asked, or in System Settings > Privacy & Security > Files and Folders. "
                        } else {
                            ""
                        };
                        receipt["hint"] = json!(format!(
                            "{privacy}To retry, run team-agent schedule cancel {} and add the reminder again. \
                             The next successful add also starts every stored reminder and sends overdue \
                             ones at once, so check team-agent schedule list first.",
                            job.id
                        ));
                    }
                }
            }
        }
        Ok(receipt)
    }
    pub fn cancel(&self, id: &str) -> Result<bool, String> {
        if followup::is_ticket(id) { return Ok(false); }
        self.path(id)?;
        // Missing cancellation is read-only, including a never-used agenda directory.
        if self.read(id)?.is_none() {
            return Ok(false);
        }
        let _lock = self.lock(id)?;
        let Some(mut job) = self.read(id)? else {
            return Ok(false);
        };
        if job.status != "active" {
            return Ok(false);
        }
        job.status = "cancelled".into();
        self.archive(&job)?;
        let _ = runtime::notify(self);
        Ok(true)
    }
    pub(crate) fn fire(&self, id: &str) -> Result<Value, String> {
        let mut job = {
            let Some(_lock) = self.lock_for(id, StdDuration::ZERO)? else {
                return Ok(json!({"claim_lock_busy":true}));
            };
            let Some(mut job) = self.read(id)? else {
                return Ok(json!({"cancelled":true}));
            };
            if job.status != "active" || job.due()? > Utc::now() {
                return Ok(json!({"not_due":true}));
            }
            if followup::is_ticket(id) {
                return self.complete_submit(&mut job, false);
            }
            job.status = "running".into();
            self.write(&job)?;
            job
        };
        let claimed_occurrence = job.occurrence;
        // Running occurrences are never automatically replayed after a crash.
        let request_id = format!("agenda:{}:{}", job.id, job.occurrence);
        let presentation = crate::messaging::presentation::PresentationRequest::default();
        let result = super::send::execute(
            super::send::Request {
                workspace: &self.workspace,
                team: Some(&self.team),
                to: "leader",
                content: &job.text,
                task_id: None,
                message_id: Some(&request_id),
                mailbox: false,
                presentation: &presentation,
                envelope: None,
            },
            super::send::Authority::Operator {
                sender: "scheduler",
            },
        );
        let _lock = self.lock(id)?;
        // Preserve additions written by a newer compatible writer while execution was in flight.
        job = self.read(id)?.ok_or("claimed agenda job disappeared")?;
        if job.status != "running" || job.occurrence != claimed_occurrence {
            return Err("agenda claim changed during execution".into());
        }
        match result {
            // A read-only admission failure proves no delivery was attempted.
            // Stored and ambiguous outcomes must never be replayed.
            Ok(receipt)
                if receipt["status"] == "refused"
                    && receipt["stored"] == false
                    && receipt["reason"] == "internal_runtime_error" =>
            {
                job.status = "active".into();
                self.write(&job)?;
                return Err("agenda admission unavailable".into());
            }
            Ok(receipt) => {
                job.result = Some(receipt);
                if let Some(ms) = job.interval_ms {
                    let interval = Duration::try_milliseconds(ms).ok_or("invalid interval")?;
                    job.due_at = Utc::now()
                        .checked_add_signed(interval)
                        .ok_or("interval overflow")?
                        .to_rfc3339();
                    job.occurrence = job.occurrence.checked_add(1).ok_or("occurrence overflow")?;
                    job.status = "active".into();
                    self.write(&job)?;
                } else {
                    job.status = "done".into();
                    self.archive(&job)?;
                }
            }
            Err(error) => {
                job.result = Some(json!({"ok":false,"error":error,"submission":"unknown"}));
                job.status = "failed".into();
                self.archive(&job)?;
            }
        }
        Ok(job.view())
    }
}

pub(crate) struct Lock(File);
impl Drop for Lock {
    fn drop(&mut self) {
        let _ = crate::platform::file_lock::unlock(&self.0);
    }
}

pub(crate) fn parse_duration(raw: &str) -> Result<Duration, String> {
    let split = raw.find(|c: char| !c.is_ascii_digit()).unwrap_or(raw.len());
    let (amount, unit) = raw.split_at(split);
    let multiplier = match unit {
        "ms" => 1,
        "s" => 1_000,
        "m" => 60_000,
        "h" => 3_600_000,
        "d" => 86_400_000,
        _ => 0,
    };
    amount.parse::<i64>().ok().and_then(|n| n.checked_mul(multiplier)).filter(|ms| *ms > 0)
        .and_then(Duration::try_milliseconds)
        .filter(|duration| Utc::now().checked_add_signed(*duration).is_some())
        .ok_or_else(|| "duration must be a positive integer followed by ms, s, m, h or d, within the supported date range".into())
}

#[cfg(test)]
mod tests;
