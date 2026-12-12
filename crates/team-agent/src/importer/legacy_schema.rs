//! Legacy writer for explicit offline schema import/repair only.
use crate::db::DbError;
use rusqlite::Connection;
use std::time::Duration;

fn retry_sqlite<T>(mut op: impl FnMut() -> rusqlite::Result<T>) -> Result<T, DbError> {
    let mut last_error = None;
    for attempt in 0..8 {
        match op() {
            Ok(value) => return Ok(value),
            Err(error) if sqlite_busy_or_locked(&error) => {
                last_error = Some(error);
                std::thread::sleep(Duration::from_millis(25 * (attempt + 1)));
            }
            Err(error) => return Err(error.into()),
        }
    }
    match last_error {
        Some(error) => Err(error.into()),
        None => Err(DbError::Schema(
            "sqlite retry exhausted without an error".to_string(),
        )),
    }
}

fn sqlite_busy_or_locked(error: &rusqlite::Error) -> bool {
    matches!(
        error,
        rusqlite::Error::SqliteFailure(err, _)
            if matches!(
                err.code,
                rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
            )
    )
}

#[cfg(test)]
pub fn open_db(path: &std::path::Path) -> Result<Connection, DbError> {
    let existed = path.exists();
    let conn = retry_sqlite(|| Connection::open(path))?;
    conn.busy_timeout(Duration::from_millis(30_000))?;
    if !existed {
        retry_sqlite(|| conn.execute_batch("PRAGMA journal_mode=WAL;"))?;
    }
    Ok(conn)
}

pub(super) fn open_initialized_db(path: &std::path::Path) -> Result<Connection, DbError> {
    let conn = open_db(path)?;
    crate::db::schema::initialize_schema(&conn, Some(path))?;
    Ok(conn)
}
