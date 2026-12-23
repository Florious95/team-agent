//! Task ownership is scoped to a team and seat, not to its current process.
//! Only selection through durable result storage holds the lock across an inbox write.
use super::seat_store;
use crate::direct_delivery::Directory;
use crate::inbox_store::{self, StoredRecord};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::path::{Path, PathBuf};

// read_json probes one byte beyond the limit. Task history has no size or age cutoff.
const MAX_BYTES: u64 = u64::MAX - 1;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Registration {
    task_id: String,
    message_id: String,
    attempt: String,
    round: String,
    excerpt: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    report_status: Option<Vec<String>>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Tasks {
    v: u8,
    // In registration order: withdrawing one attempt also restores the previous
    // status list and the first surviving excerpt, without undoing other sends.
    registrations: Vec<Registration>,
    last_reported: Option<String>,
    // Only the closing result is eligible for a retry while other tasks are open.
    closed: BTreeMap<String, String>,
}

impl Tasks {
    fn empty() -> Self {
        Self {
            v: 2,
            registrations: Vec::new(),
            last_reported: None,
            closed: BTreeMap::new(),
        }
    }

    fn read(path: &Path, directory: &Directory, agent: &str) -> Result<Self, String> {
        let row = &directory.state["agents"][agent];
        let mut tasks = Self::empty();
        let Some(value) = seat_store::read_json(path, MAX_BYTES)? else {
            let legacy = &row["last_submitted_task"];
            tasks.last_reported = legacy
                .as_str()
                .or_else(|| legacy["task_id"].as_str())
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            return Ok(tasks);
        };
        match value["v"].as_u64() {
            Some(1) => {
                let task = value["task_id"].as_str().ok_or("invalid legacy task id")?;
                if !value["endpoint"].is_object() || value.get("pid").is_none() {
                    return Err("invalid legacy task context".into());
                }
                let endpoint = directory
                    .endpoint(agent)
                    .ok()
                    .and_then(|e| serde_json::to_value(e).ok());
                if !task.is_empty()
                    && endpoint.as_ref() == value.get("endpoint")
                    && value["pid"] == row["pid"]
                {
                    tasks.last_reported = Some(task.to_owned());
                }
                Ok(tasks)
            }
            Some(2) => {
                serde_json::from_value(value).map_err(|e| format!("invalid task context: {e}"))
            }
            _ => Err("unsupported task context version".into()),
        }
    }

    fn open(&self) -> impl Iterator<Item = &Registration> {
        let mut seen = BTreeSet::new();
        self.registrations
            .iter()
            .filter(move |r| seen.insert(&r.task_id))
    }

    fn describe(&self) -> String {
        self.open()
            .map(|r| format!("{} ({})", json!(r.task_id), json!(r.excerpt)))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

struct Lock {
    path: PathBuf,
    _file: File,
}

impl Lock {
    fn acquire(workspace: &Path, team: Option<&str>, agent: &str) -> Result<Self, String> {
        let path = inbox_store::task_path(workspace, agent, team)?;
        let locks = path.parent().unwrap().join(".locks");
        seat_store::private_dir(&locks)?;
        let file = seat_store::open_file(&locks.join(format!("{agent}.context")), false)?;
        file.lock().map_err(|e| e.to_string())?;
        Ok(Self { path, _file: file })
    }

    fn read(directory: &Directory, agent: &str) -> Result<(Self, Tasks), String> {
        let lock = Self::acquire(&directory.workspace, directory.team.as_deref(), agent)?;
        let tasks = Tasks::read(&lock.path, directory, agent)?;
        Ok((lock, tasks))
    }

    fn save(&self, tasks: &Tasks) -> Result<(), String> {
        seat_store::write_json(&self.path, &json!(tasks), MAX_BYTES)
    }
}

pub(crate) fn clear(workspace: &Path, team: &str, agent: &str) -> Result<(), String> {
    // An explicit empty document also prevents a stale snapshot hint resurfacing.
    Lock::acquire(workspace, Some(team), agent)?.save(&Tasks::empty())
}

pub(super) fn advisory(directory: &Directory, agent: &str) -> Option<String> {
    let path =
        inbox_store::task_path(&directory.workspace, agent, directory.team.as_deref()).ok()?;
    let tasks = Tasks::read(&path, directory, agent).ok()?;
    let mut open = tasks.open();
    match (open.next(), open.next()) {
        (None, _) => tasks.last_reported.clone(),
        (Some(r), None) => Some(r.task_id.clone()),
        _ => None,
    }
}

pub(super) fn register(
    directory: &Directory,
    agent: &str,
    task: &str,
    message_id: &str,
    content: &str,
    report_status: Option<&[String]>,
) -> Result<String, String> {
    let (lock, mut tasks) = Lock::read(directory, agent)?;
    let attempt = seat_store::random_instance()?;
    let round = tasks
        .registrations
        .iter()
        .find(|r| r.task_id == task)
        .map_or_else(|| attempt.clone(), |r| r.round.clone());
    let excerpt = content
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or_default()
        .chars()
        .take(80)
        .collect();
    tasks.registrations.push(Registration {
        task_id: task.into(),
        message_id: message_id.into(),
        attempt: attempt.clone(),
        round,
        excerpt,
        report_status: report_status.map(<[String]>::to_vec),
    });
    lock.save(&tasks)?;
    Ok(attempt)
}

pub(super) fn withdraw(directory: &Directory, agent: &str, attempt: &str) -> Result<(), String> {
    let (lock, mut tasks) = Lock::read(directory, agent)?;
    if let Some(index) = tasks
        .registrations
        .iter()
        .position(|r| r.attempt == attempt)
    {
        tasks.registrations.remove(index);
        lock.save(&tasks)?;
    }
    Ok(())
}

pub(crate) enum ReportError {
    Invalid(String),
    Runtime(String),
}
impl From<String> for ReportError {
    fn from(error: String) -> Self {
        Self::Runtime(error)
    }
}

pub(crate) struct Report {
    lock: Lock,
    tasks: Tasks,
    pub(super) round: Option<String>,
    pub(super) duplicate: Option<StoredRecord>,
}

impl Report {
    /// Called only after argument, evidence and presentation validation. The
    /// lock travels with this one report, and is consumed before notification.
    pub(crate) fn select(
        workspace: &Path,
        team: &str,
        sender: &str,
        envelope: &mut Value,
    ) -> Result<Self, ReportError> {
        let directory = crate::direct_delivery::directory(workspace, Some(team))?;
        let (lock, tasks) = Lock::read(&directory, sender)?;
        let mut report = Self {
            lock,
            tasks,
            round: None,
            duplicate: None,
        };
        let tasks = &report.tasks;
        let id = &envelope["task_id"];
        if id.is_null() || id.as_str().is_some_and(|s| s.trim().is_empty()) {
            let mut open = tasks.open();
            envelope["task_id"] = match (open.next(), open.next()) {
                (None, _) => json!(tasks.last_reported.as_deref().unwrap_or("manual")),
                (Some(r), None) => json!(r.task_id),
                _ => {
                    return Err(ReportError::Invalid(format!(
                        "report_result requires task_id because several tasks are open: {}",
                        tasks.describe()
                    )))
                }
            };
        }
        let id = &envelope["task_id"];
        let mut registrations = tasks
            .registrations
            .iter()
            .rev()
            .filter(|r| id == &r.task_id);
        if let Some(latest) = registrations.next() {
            let allowed = latest
                .report_status
                .as_ref()
                .or_else(|| registrations.find_map(|r| r.report_status.as_ref()));
            if let Some(allowed) = allowed {
                let status = envelope["status"].as_str().unwrap_or_default().trim();
                if !allowed.iter().any(|word| word == status) {
                    let list = allowed
                        .iter()
                        .map(|word| json!(word).to_string())
                        .collect::<Vec<_>>()
                        .join(", ");
                    return Err(ReportError::Invalid(format!(
                        "report_result status {} is not allowed for task {id}; allowed: {list}",
                        json!(status)
                    )));
                }
            }
            report.round = Some(latest.round.clone());
        } else {
            if let Some(key) = id.as_str().and_then(|id| tasks.closed.get(id)) {
                report.duplicate = inbox_store::recent_report(
                    &directory.workspace,
                    directory.team.as_deref().unwrap_or(team),
                    sender,
                    key,
                    envelope,
                )?;
            }
            if report.duplicate.is_none() && !tasks.registrations.is_empty() {
                return Err(ReportError::Invalid(format!(
                    "report_result task_id {id} is not open; open tasks: {}",
                    tasks.describe()
                )));
            }
        }
        Ok(report)
    }

    pub(super) fn close(mut self, stored: &StoredRecord) -> Result<(), String> {
        if self.round.is_some() {
            let id = stored.record["task_id"]
                .as_str()
                .ok_or("missing result task id")?;
            let key = stored.record["request_id"]
                .as_str()
                .ok_or("missing result request id")?;
            self.tasks.registrations.retain(|r| r.task_id != id);
            self.tasks.last_reported = Some(id.to_owned());
            self.tasks.closed.insert(id.to_owned(), key.to_owned());
            self.lock.save(&self.tasks)?;
        }
        Ok(())
    }
}
