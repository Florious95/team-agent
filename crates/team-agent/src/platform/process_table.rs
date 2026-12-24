//! A system-wide shutdown process sample. Tree queries only inspect the supplied rows.

use crate::os_probe::{bounded_command_output_with_probe, DEFAULT_TIMEOUT};
use std::fmt;
use std::ops::Deref;
use std::process::Command;
use std::time::Instant;

#[derive(Clone, Debug)]
pub(crate) struct ProcessRow {
    pub(crate) pid: u32,
    pub(crate) ppid: u32,
    pub(crate) pgid: Option<u32>,
    pub(crate) session: Option<u32>,
    pub(crate) command: String,
}

fn parse_process_info(line: &str) -> Option<ProcessRow> {
    let mut parts = line.split_whitespace();
    let pid = parts.next()?.parse::<u32>().ok()?;
    let ppid = parts.next()?.parse::<u32>().ok()?;
    let pgid = parts.next().and_then(|raw| raw.parse::<u32>().ok());
    let session = parts.next().and_then(|raw| raw.parse::<u32>().ok());
    let command = parts.collect::<Vec<_>>().join(" ");
    Some(ProcessRow {
        pid,
        ppid,
        pgid,
        session,
        command,
    })
}

#[derive(Clone, Copy)]
pub(crate) enum TableQuery {
    Shutdown,
    Parents,
    LiveParents,
    Commands,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SampleCoverage {
    Complete,
    Partial { skipped_rows: usize },
    Failed(String),
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum QueryScope {
    AllProcesses,
}

pub(crate) struct ProcessTable {
    pub(crate) scope: QueryScope,
    /// Start of the query and its nominal deadline under the OS probe budget.
    pub(crate) sampled_at: Instant,
    pub(crate) deadline: Instant,
    pub(crate) coverage: SampleCoverage,
    rows: Vec<ProcessRow>,
}

// Keep sample diagnostics compact and avoid printing system-wide command lines.
impl fmt::Debug for ProcessTable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProcessTable")
            .field("scope", &self.scope)
            .field("sampled_at", &self.sampled_at)
            .field("deadline", &self.deadline)
            .field("coverage", &self.coverage)
            .field("row_count", &self.rows.len())
            .finish()
    }
}

impl ProcessTable {
    pub(crate) fn sample() -> Self {
        Self::sample_query(TableQuery::Shutdown)
    }

    pub(crate) fn sample_query(query: TableQuery) -> Self {
        let (args, label): (&[&str], _) = match query {
            TableQuery::Shutdown => (&["-axo", "pid=,ppid=,pgid=,sess=,command="], "ps_table"),
            TableQuery::Parents => (&["-axo", "pid=,ppid="], "ps_parent"),
            TableQuery::LiveParents => (&["-axo", "pid=,ppid=,stat=,comm="], "ps_parent"),
            TableQuery::Commands => (&["-axww", "-o", "pid=,command="], "ps_table"),
        };
        Self::sample_with(|| {
            let output =
                bounded_command_output_with_probe(Command::new("ps").args(args), label, None)
                    .map_err(|error| error.to_string())?;
            if !output.status.success() {
                return Err(format!("ps exited with status {:?}", output.status.code()));
            }
            Ok(Self::parse_query(
                query,
                String::from_utf8_lossy(&output.stdout).lines(),
            ))
        })
    }

    pub(crate) fn sample_with(
        read: impl FnOnce() -> Result<(Vec<ProcessRow>, usize), String>,
    ) -> Self {
        let sampled_at = Instant::now();
        let deadline = sampled_at + DEFAULT_TIMEOUT;
        let (rows, coverage) = match read() {
            Ok((rows, 0)) => (rows, SampleCoverage::Complete),
            Ok((rows, skipped_rows)) => (rows, SampleCoverage::Partial { skipped_rows }),
            Err(error) => (Vec::new(), SampleCoverage::Failed(error)),
        };
        Self {
            scope: QueryScope::AllProcesses,
            sampled_at,
            deadline,
            coverage,
            rows,
        }
    }

    #[cfg(test)]
    pub(crate) fn parse(
        lines: impl IntoIterator<Item = impl AsRef<str>>,
    ) -> (Vec<ProcessRow>, usize) {
        Self::parse_query(TableQuery::Shutdown, lines)
    }

    fn parse_query(
        query: TableQuery,
        lines: impl IntoIterator<Item = impl AsRef<str>>,
    ) -> (Vec<ProcessRow>, usize) {
        let mut rows = Vec::new();
        let mut skipped = 0;
        for line in lines {
            let line = line.as_ref().trim();
            let row = match query {
                TableQuery::Shutdown => parse_process_info(line),
                TableQuery::Parents | TableQuery::LiveParents | TableQuery::Commands => (|| {
                    let (pid, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
                    let (ppid, command) = match query {
                        TableQuery::Parents => (rest.trim().parse().ok()?, String::new()),
                        TableQuery::LiveParents => {
                            let mut fields = rest.split_whitespace();
                            let ppid = fields.next()?.parse().ok()?;
                            if fields.next()?.contains('Z') {
                                return None;
                            }
                            (ppid, String::new())
                        }
                        _ => (0, rest.trim().to_owned()),
                    };
                    Some(ProcessRow {
                        pid: pid.parse().ok()?,
                        ppid,
                        pgid: None,
                        session: None,
                        command,
                    })
                })(),
            };
            match row {
                Some(row) => rows.push(row),
                None => skipped += 1,
            }
        }
        (rows, skipped)
    }

    pub(crate) fn descendants_sorted(&self, root: u32) -> Vec<u32> {
        let mut descendants = process_tree_from_table(root, self);
        descendants.sort_unstable();
        descendants
    }

    pub(crate) fn parent_tree(root: u32) -> std::io::Result<Vec<u32>> {
        let table = Self::sample_query(TableQuery::Parents);
        if let SampleCoverage::Failed(error) = &table.coverage {
            return Err(std::io::Error::other(error.clone()));
        }
        Ok(table.descendants_sorted(root))
    }

    pub(crate) fn into_rows(self) -> Vec<ProcessRow> {
        self.rows
    }
}

// Protection and signal consumers borrow the same rows without sampling again.
impl Deref for ProcessTable {
    type Target = [ProcessRow];

    fn deref(&self) -> &Self::Target {
        &self.rows
    }
}

pub(crate) fn process_tree_from_table(root_pid: u32, table: &[ProcessRow]) -> Vec<u32> {
    if root_pid == 0 {
        return Vec::new();
    }
    let mut out = vec![root_pid];
    let mut seen = std::collections::BTreeSet::new();
    seen.insert(root_pid);
    let mut index = 0;
    while index < out.len() {
        let parent = out[index];
        for process in table {
            if process.ppid == parent && seen.insert(process.pid) {
                out.push(process.pid);
            }
        }
        index += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_sample_preserves_rows_and_breadth_first_order() {
        let table = ProcessTable::sample_with(|| {
            Ok(ProcessTable::parse([
                "8 3 1 1 grandchild",
                "6 4 - - first    child",
                "3 4 1 1 second",
                "4 8 1 1 cycle",
                "6 4 1 1 duplicate",
                "4 4 1 1 self",
                "missing-parent",
            ]))
        });
        assert_eq!(table.scope, QueryScope::AllProcesses);
        assert_eq!(table.deadline - table.sampled_at, DEFAULT_TIMEOUT);
        assert_eq!(table.coverage, SampleCoverage::Partial { skipped_rows: 1 });
        assert_eq!(table.len(), 6);
        assert_eq!((table[1].pgid, table[1].session), (None, None));
        assert_eq!(table[1].command, "first child");
        assert_eq!(process_tree_from_table(4, &table), [4, 6, 3, 8]);
        assert_eq!(process_tree_from_table(99, &table), [99]);
        assert!(process_tree_from_table(0, &table).is_empty());
    }

    #[test]
    fn failed_probe_retains_error_and_differs_from_empty_success() {
        let failed = ProcessTable::sample_with(|| Err("ps unavailable".to_owned()));
        let empty =
            ProcessTable::sample_with(|| Ok(ProcessTable::parse(std::iter::empty::<&str>())));
        assert!(failed.is_empty() && empty.is_empty());
        assert_eq!(
            failed.coverage,
            SampleCoverage::Failed("ps unavailable".to_owned())
        );
        assert_eq!(empty.coverage, SampleCoverage::Complete);
    }
}
