#![deny(dead_code, unused_imports, unused_variables)]

use crate::cli::CliError;
use serde_json::{json, Value};
use std::path::Path;

///
/// `fix_schema_layout`(`--fix-schema`)/`schema_diagnosis`。
pub fn fix_schema(workspace: &Path) -> Result<Value, CliError> {
    let db_path = workspace.join(".team").join("runtime").join("team.db");
    let result =
        crate::db::migration::fix_schema_layout(workspace, crate::db::schema::SCHEMA_VERSION)
            .map_err(|e| CliError::Runtime(e.to_string()))?;
    match result {
        crate::db::migration::FixResult::Missing(diagnosis) => Ok(fix_schema_value(
            &db_path,
            diagnosis,
            false,
            Vec::new(),
            None,
            None,
        )),
        crate::db::migration::FixResult::Blocked { reason } => Ok(json!({
            "ok": false,
            "status": "blocked",
            "db_path": db_path.to_string_lossy().to_string(),
            "schema_version": crate::db::schema::SCHEMA_VERSION,
            "reason": reason,
            "fixed": false,
        })),
        crate::db::migration::FixResult::Fixed {
            diagnosis,
            rebuilds,
        } => {
            let backup = rebuilds
                .first()
                .map(|event| event.backup_path.clone())
                .unwrap_or_else(|| backup_path_preview(&db_path, diagnosis.user_version));
            Ok(fix_schema_value(
                &db_path,
                diagnosis,
                true,
                rebuild_values(rebuilds),
                Some(backup),
                Some("none"),
            ))
        }
    }
}

fn backup_path_preview(db_path: &Path, user_version: i64) -> String {
    let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%SZ");
    db_path
        .with_file_name(format!(
            "team.db.pre-migration-{stamp}-from-v{user_version}.bak"
        ))
        .to_string_lossy()
        .to_string()
}

fn rebuild_values(events: Vec<crate::db::migration::RebuildEvent>) -> Vec<Value> {
    events
        .into_iter()
        .map(|event| {
            json!({
                "table": event.table,
                "from_layout_columns": event.from_layout_columns,
                "to_layout_columns": event.to_layout_columns,
                "backup_path": event.backup_path,
                "row_count_before": event.row_count_before,
                "row_count_after": event.row_count_after,
                "missing": event.missing,
            })
        })
        .collect()
}

fn fix_schema_value(
    db_path: &Path,
    diagnosis: crate::db::migration::Diagnosis,
    fixed: bool,
    rebuilds: Vec<Value>,
    backup: Option<String>,
    recommended_action: Option<&str>,
) -> Value {
    json!({
        "ok": diagnosis.ok,
        "status": diagnosis.status,
        "db_path": db_path.to_string_lossy().to_string(),
        "schema_version": crate::db::schema::SCHEMA_VERSION,
        "user_version": diagnosis.user_version,
        "layout_diffs": diagnosis.layout_diffs,
        "recommended_action": recommended_action.unwrap_or("none"),
        "would_backup_path": backup,
        "fixed": fixed,
        "rebuilds": rebuilds,
    })
}
