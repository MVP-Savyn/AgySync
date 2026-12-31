use crate::config::{atomic_write_str, AppPaths};
use crate::error::{AgySyncError, Result};
use crate::models::{OsKind, SyncConfig};
use crate::path_mapper::PathMapper;
use crate::sanitizer::Sanitizer;
use crate::sqlite_sync::{snapshot_sqlite_wal_safe, SqliteSyncStats};
use rusqlite::types::{Value as SqlValue, ValueRef};
use rusqlite::{params_from_iter, Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::{Number, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tempfile::TempDir;

pub const OPENCODE_DB_NAME: &str = "opencode.db";
pub const VAULT_OPENCODE_DB_DIR: &str = "opencode_db";
pub const OPENCODE_SCHEMA_FILE: &str = "schema.sql";

/// Ordered parent-before-child list of non-sensitive OpenCode tables to synchronize.
/// Sensitive auth/account/machine tables (`account`, `account_state`, `control_account`,
/// `credential`, `machine`) are intentionally omitted.
pub const OPENCODE_SYNCED_TABLES: &[&str] = &[
    "project",
    "project_directory",
    "worktree",
    "session",
    "message",
    "part",
    "session_v2",
    "session_message",
    "session_part",
    "todo",
];

const PATH_COLUMNS: &[&str] = &[
    "worktree",
    "directory",
    "path",
    "sandboxes",
    "root_path",
    "workspace_path",
];

const JSON_DATA_COLUMNS: &[&str] = &["data"];

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SerializedRow {
    #[serde(rename = "__pk")]
    pk: String,
    #[serde(flatten)]
    cols: BTreeMap<String, Value>,
}

/// Returns `true` if OpenCode is installed or initialized on this machine.
pub fn is_opencode_detected(paths: &AppPaths) -> bool {
    let db = paths.opencode_data_dir.join(OPENCODE_DB_NAME);
    let json = paths.opencode_config_dir.join("opencode.json");
    let jsonc = paths.opencode_config_dir.join("opencode.jsonc");
    db.is_file() || json.is_file() || jsonc.is_file()
}

fn filter_safe_opencode_ddl(ddl: &str) -> Vec<String> {
    let mut allowed = Vec::new();
    for raw_stmt in ddl.split(';') {
        let stmt = raw_stmt
            .lines()
            .filter(|l| !l.trim_start().starts_with("--"))
            .collect::<Vec<_>>()
            .join("\n");
        let trimmed = stmt.trim();
        if trimmed.is_empty() {
            continue;
        }
        let upper = trimmed.to_ascii_uppercase();
        let is_create_table = upper.starts_with("CREATE TABLE ");
        let is_create_index =
            upper.starts_with("CREATE INDEX ") || upper.starts_with("CREATE UNIQUE INDEX ");
        if (!is_create_table && !is_create_index)
            || upper.contains("TRIGGER")
            || upper.contains("ATTACH")
            || upper.contains("PRAGMA")
        {
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        let targets_synced = OPENCODE_SYNCED_TABLES.iter().any(|tbl| {
            let needle_table = format!(" {tbl} ");
            let needle_paren = format!(" {tbl}(");
            let needle_quote = format!("\"{tbl}\"");
            let needle_tick = format!("`{tbl}`");
            let needle_bracket = format!("[{tbl}]");
            lower.contains(&needle_table)
                || lower.contains(&needle_paren)
                || lower.contains(&needle_quote)
                || lower.contains(&needle_tick)
                || lower.contains(&needle_bracket)
        });
        if targets_synced {
            allowed.push(format!("{trimmed};"));
        }
    }
    allowed
}

pub(crate) fn table_exists(conn: &Connection, table_name: &str) -> Result<bool> {
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
            [table_name],
            |r| r.get(0),
        )
        .map_err(|e| AgySyncError::Sqlite(format!("Failed to check table {table_name}: {e}")))?;
    Ok(count > 0)
}

pub(crate) fn vault_opencode_db_dir(effective_opencode_paths: &AppPaths) -> PathBuf {
    effective_opencode_paths
        .vault_dir
        .join(VAULT_OPENCODE_DB_DIR)
}

/// Export OpenCode's `opencode.db` conversation/session/project tables into deterministic
/// canonical JSONL files inside the OpenSync vault, translating paths and redacting secrets.
pub fn export_opencode_db(
    paths: &AppPaths,
    config: &SyncConfig,
    os: OsKind,
) -> Result<SqliteSyncStats> {
    if !config.opencode.sync_sessions_db {
        return Ok(SqliteSyncStats::default());
    }

    let effective = paths.for_session(crate::models::AppSessionKind::OpenCode).with_config_overrides(config);
    let live_db = effective.opencode_data_dir.join(OPENCODE_DB_NAME);
    if !live_db.is_file() {
        return Ok(SqliteSyncStats::default());
    }

    let snap_dir = TempDir::new()?;
    let snap_path = snap_dir.path().join("snapshot.db");
    snapshot_sqlite_wal_safe(&live_db, &snap_path)?;

    let conn = Connection::open_with_flags(&snap_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| AgySyncError::Sqlite(format!("Failed to open OpenCode snapshot DB: {e}")))?;

    let mapped_ws = crate::vault_sync::effective_workspaces_for_mapping(config);
    let mapper = PathMapper::new(os, &effective.home_dir, &mapped_ws);
    let sanitizer = Sanitizer::from_config(&config.sanitizer)?;
    let vault_db_dir = vault_opencode_db_dir(&effective);
    fs::create_dir_all(&vault_db_dir).map_err(|e| AgySyncError::io_path(&vault_db_dir, e))?;

    // Save DDL for synced tables so fresh OS machines can initialize an empty DB before first launch.
    if let Ok(ddl) = collect_synced_schema_ddl(&conn) {
        if !ddl.trim().is_empty() {
            let schema_path = vault_db_dir.join(OPENCODE_SCHEMA_FILE);
            write_if_changed(&schema_path, &ddl)?;
        }
    }

    let mut total_exported = 0usize;
    for table in OPENCODE_SYNCED_TABLES {
        if !table_exists(&conn, table)? {
            continue;
        }
        let pk_cols = table_primary_keys(&conn, table)?;
        let local_rows = read_table_rows(&conn, table, &pk_cols)?;
        let jsonl_path = vault_db_dir.join(format!("{table}.jsonl"));

        let mut merged: BTreeMap<String, SerializedRow> = BTreeMap::new();
        if jsonl_path.is_file() {
            for row in read_jsonl_rows(&jsonl_path)? {
                merged.insert(row.pk.clone(), row);
            }
        }

        for mut row in local_rows {
            transform_row_for_vault(&mut row, &mapper, &sanitizer);
            let replace = match merged.get(&row.pk) {
                None => true,
                Some(existing) => is_incoming_newer_or_equal(&row, existing),
            };
            if replace {
                merged.insert(row.pk.clone(), row);
                total_exported += 1;
            }
        }

        let mut lines = Vec::with_capacity(merged.len());
        for row in merged.values() {
            lines.push(serde_json::to_string(row)?);
        }
        let content = if lines.is_empty() {
            String::new()
        } else {
            format!("{}\n", lines.join("\n"))
        };
        write_if_changed(&jsonl_path, &content)?;
    }

    Ok(SqliteSyncStats {
        exported_rows: total_exported,
        merged_rows: 0,
    })
}

/// Merge remote OpenCode tables from the OpenSync vault JSONL files back into the local
/// `opencode.db` safely (denormalizing paths for the local OS, never overwriting newer local rows).
pub fn import_opencode_db(
    paths: &AppPaths,
    config: &SyncConfig,
    os: OsKind,
) -> Result<SqliteSyncStats> {
    if !config.opencode.sync_sessions_db {
        return Ok(SqliteSyncStats::default());
    }

    let effective = paths.for_session(crate::models::AppSessionKind::OpenCode).with_config_overrides(config);
    let vault_db_dir = vault_opencode_db_dir(&effective);
    if !vault_db_dir.is_dir() {
        return Ok(SqliteSyncStats::default());
    }

    let live_db = effective.opencode_data_dir.join(OPENCODE_DB_NAME);
    if !live_db.is_file() {
        let schema_path = vault_db_dir.join(OPENCODE_SCHEMA_FILE);
        if !schema_path.is_file() {
            return Ok(SqliteSyncStats::default());
        }
        if let Some(parent) = live_db.parent() {
            fs::create_dir_all(parent).map_err(|e| AgySyncError::io_path(parent, e))?;
        }
        let ddl = fs::read_to_string(&schema_path)
            .map_err(|e| AgySyncError::io_path(&schema_path, e))?;
        if ddl.trim().is_empty() {
            return Ok(SqliteSyncStats::default());
        }
        let safe_ddl = filter_safe_opencode_ddl(&ddl);
        if safe_ddl.is_empty() {
            return Ok(SqliteSyncStats::default());
        }
        let init_conn = Connection::open(&live_db)
            .map_err(|e| AgySyncError::Sqlite(format!("Failed to initialize OpenCode DB: {e}")))?;
        for stmt in safe_ddl {
            init_conn
                .execute_batch(&stmt)
                .map_err(|e| AgySyncError::Sqlite(format!("Failed to apply OpenCode schema DDL: {e}")))?;
        }
    }

    let mapped_ws = crate::vault_sync::effective_workspaces_for_mapping(config);
    let mapper = PathMapper::new(os, &effective.home_dir, &mapped_ws);
    let mut conn = Connection::open(&live_db)
        .map_err(|e| AgySyncError::Sqlite(format!("Failed to open live OpenCode DB: {e}")))?;
    conn.busy_timeout(Duration::from_secs(5))
        .map_err(|e| AgySyncError::Sqlite(format!("Failed to set busy_timeout: {e}")))?;

    // Temporarily disable FK enforcement during cross-machine batch upsert so session parent links
    // or partial histories never abort the merge.
    let _ = conn.execute_batch("PRAGMA foreign_keys = OFF;");

    let mut total_merged = 0usize;
    let tx = conn
        .transaction()
        .map_err(|e| AgySyncError::Sqlite(format!("Failed to start OpenCode merge tx: {e}")))?;

    for table in OPENCODE_SYNCED_TABLES {
        let jsonl_path = vault_db_dir.join(format!("{table}.jsonl"));
        if !jsonl_path.is_file() || !table_exists(&tx, table)? {
            continue;
        }
        let remote_rows = read_jsonl_rows(&jsonl_path)?;
        if remote_rows.is_empty() {
            continue;
        }

        let live_cols = table_columns(&tx, table)?;
        let pk_cols = table_primary_keys(&tx, table)?;
        if live_cols.is_empty() || pk_cols.is_empty() {
            continue;
        }

        // Load existing updated timestamps keyed by PK so we never overwrite newer local rows.
        let local_rows = read_table_rows(&tx, table, &pk_cols)?;
        let mut local_by_pk: BTreeMap<String, SerializedRow> = BTreeMap::new();
        for row in local_rows {
            local_by_pk.insert(row.pk.clone(), row);
        }

        for mut remote in remote_rows {
            denormalize_row_from_vault(&mut remote, &mapper);
            if let Some(local) = local_by_pk.get(&remote.pk) {
                if !is_incoming_strictly_newer(&remote, local) {
                    continue;
                }
            }

            // Only insert/replace columns that exist in the local OpenCode schema version.
            let insert_cols: Vec<String> = live_cols
                .iter()
                .filter(|col| remote.cols.contains_key(*col))
                .cloned()
                .collect();
            if insert_cols.is_empty() {
                continue;
            }

            let col_list = insert_cols
                .iter()
                .map(|c| quote_ident(c))
                .collect::<Vec<_>>()
                .join(", ");
            let placeholders = (1..=insert_cols.len())
                .map(|i| format!("?{i}"))
                .collect::<Vec<_>>()
                .join(", ");

            let sql = format!(
                "INSERT OR REPLACE INTO {} ({col_list}) VALUES ({placeholders})",
                quote_ident(table)
            );
            let params: Vec<SqlValue> = insert_cols
                .iter()
                .map(|c| json_to_sql_value(remote.cols.get(c).unwrap_or(&Value::Null)))
                .collect();

            tx.execute(&sql, params_from_iter(params)).map_err(|e| {
                AgySyncError::Sqlite(format!("Failed to upsert row into {table}: {e}"))
            })?;
            total_merged += 1;
        }
    }

    tx.commit()
        .map_err(|e| AgySyncError::Sqlite(format!("Failed to commit OpenCode DB merge: {e}")))?;
    let _ = conn.execute_batch("PRAGMA foreign_keys = ON;");

    Ok(SqliteSyncStats {
        exported_rows: 0,
        merged_rows: total_merged,
    })
}

fn collect_synced_schema_ddl(conn: &Connection) -> Result<String> {
    let mut stmt = conn
        .prepare(
            "SELECT type, name, tbl_name, sql FROM sqlite_master
             WHERE sql IS NOT NULL AND type IN ('table', 'index')
             ORDER BY CASE type WHEN 'table' THEN 0 ELSE 1 END, name",
        )
        .map_err(|e| AgySyncError::Sqlite(format!("Failed to read OpenCode schema: {e}")))?;

    let mut stmts = Vec::new();
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        })
        .map_err(|e| AgySyncError::Sqlite(format!("Failed to iterate sqlite_master: {e}")))?;

    for row in rows {
        let (_kind, name, tbl_name, sql) =
            row.map_err(|e| AgySyncError::Sqlite(format!("Schema row decode error: {e}")))?;
        if name.starts_with("sqlite_") {
            continue;
        }
        if OPENCODE_SYNCED_TABLES.contains(&tbl_name.as_str()) {
            let clean = sql.trim().trim_end_matches(';');
            stmts.push(format!("{clean};"));
        }
    }
    Ok(stmts.join("\n\n"))
}

fn table_columns(conn: &Connection, table: &str) -> Result<Vec<String>> {
    let pragma = format!("PRAGMA table_info({})", quote_ident(table));
    let mut stmt = conn
        .prepare(&pragma)
        .map_err(|e| AgySyncError::Sqlite(format!("PRAGMA table_info({table}) failed: {e}")))?;
    let rows = stmt
        .query_map([], |r| r.get::<_, String>(1))
        .map_err(|e| AgySyncError::Sqlite(format!("PRAGMA columns read failed: {e}")))?;
    let mut cols = Vec::new();
    for c in rows {
        cols.push(c.map_err(|e| AgySyncError::Sqlite(format!("Column name error: {e}")))?);
    }
    Ok(cols)
}

fn table_primary_keys(conn: &Connection, table: &str) -> Result<Vec<String>> {
    let pragma = format!("PRAGMA table_info({})", quote_ident(table));
    let mut stmt = conn
        .prepare(&pragma)
        .map_err(|e| AgySyncError::Sqlite(format!("PRAGMA table_info({table}) failed: {e}")))?;
    let rows = stmt
        .query_map([], |r| Ok((r.get::<_, String>(1)?, r.get::<_, i64>(5)?)))
        .map_err(|e| AgySyncError::Sqlite(format!("PRAGMA PK read failed: {e}")))?;

    let mut all_cols = Vec::new();
    let mut pks: Vec<(i64, String)> = Vec::new();
    for item in rows {
        let (name, pk_idx) =
            item.map_err(|e| AgySyncError::Sqlite(format!("PK decode error: {e}")))?;
        all_cols.push(name.clone());
        if pk_idx > 0 {
            pks.push((pk_idx, name));
        }
    }
    if !pks.is_empty() {
        pks.sort_by_key(|(idx, _)| *idx);
        return Ok(pks.into_iter().map(|(_, n)| n).collect());
    }
    Ok(all_cols)
}

fn read_table_rows(
    conn: &Connection,
    table: &str,
    pk_cols: &[String],
) -> Result<Vec<SerializedRow>> {
    let sql = format!("SELECT * FROM {}", quote_ident(table));
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| AgySyncError::Sqlite(format!("Failed to prepare SELECT on {table}: {e}")))?;
    let col_names: Vec<String> = stmt.column_names().iter().map(|s| (*s).to_string()).collect();

    let rows_iter = stmt
        .query_map([], |row| {
            let mut cols = BTreeMap::new();
            for (idx, col_name) in col_names.iter().enumerate() {
                let val_ref = row.get_ref(idx)?;
                cols.insert(col_name.clone(), sql_ref_to_json(val_ref));
            }
            Ok(cols)
        })
        .map_err(|e| AgySyncError::Sqlite(format!("Failed to query {table}: {e}")))?;

    let mut out = Vec::new();
    for item in rows_iter {
        let cols = item.map_err(|e| AgySyncError::Sqlite(format!("Row decode failed: {e}")))?;
        let pk = compute_pk_key(&cols, pk_cols);
        out.push(SerializedRow { pk, cols });
    }
    Ok(out)
}

fn compute_pk_key(cols: &BTreeMap<String, Value>, pk_cols: &[String]) -> String {
    pk_cols
        .iter()
        .map(|k| match cols.get(k) {
            Some(Value::String(s)) => s.clone(),
            Some(other) => other.to_string(),
            None => String::new(),
        })
        .collect::<Vec<_>>()
        .join("\x1f")
}

fn transform_row_for_vault(row: &mut SerializedRow, mapper: &PathMapper, sanitizer: &Sanitizer) {
    for (col, val) in &mut row.cols {
        if let Value::String(text) = val {
            if PATH_COLUMNS.contains(&col.as_str()) {
                *text = mapper.normalize_text(text);
            } else if JSON_DATA_COLUMNS.contains(&col.as_str()) {
                if let Ok(normalized) = mapper.normalize_file(Path::new("row.json"), text) {
                    *text = sanitize_json_preserving_validity(&normalized, sanitizer);
                    continue;
                }
            }
            *text = sanitizer.sanitize_str(text).content;
        }
    }
}

fn denormalize_row_from_vault(row: &mut SerializedRow, mapper: &PathMapper) {
    for (col, val) in &mut row.cols {
        if let Value::String(text) = val {
            if PATH_COLUMNS.contains(&col.as_str()) {
                *text = mapper.denormalize_text(text);
            } else if JSON_DATA_COLUMNS.contains(&col.as_str()) {
                if let Ok(denorm) = mapper.denormalize_file(Path::new("row.json"), text) {
                    *text = denorm;
                }
            }
        }
    }
}

fn sanitize_json_preserving_validity(raw: &str, sanitizer: &Sanitizer) -> String {
    if let Ok(mut parsed) = serde_json::from_str::<Value>(raw) {
        sanitize_json_value(&mut parsed, sanitizer);
        serde_json::to_string(&parsed).unwrap_or_else(|_| raw.to_string())
    } else {
        sanitizer.sanitize_str(raw).content
    }
}

fn sanitize_json_value(val: &mut Value, sanitizer: &Sanitizer) {
    match val {
        Value::String(s) => {
            *s = sanitizer.sanitize_str(s).content;
        }
        Value::Array(items) => {
            for item in items {
                sanitize_json_value(item, sanitizer);
            }
        }
        Value::Object(map) => {
            for (_, v) in map.iter_mut() {
                sanitize_json_value(v, sanitizer);
            }
        }
        _ => {}
    }
}

fn row_updated_score(row: &SerializedRow) -> Option<i64> {
    let val = row
        .cols
        .get("time_updated")
        .or_else(|| row.cols.get("time_created"))?;
    match val {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn is_incoming_newer_or_equal(incoming: &SerializedRow, existing: &SerializedRow) -> bool {
    match (row_updated_score(incoming), row_updated_score(existing)) {
        (Some(a), Some(b)) => a >= b,
        (Some(_), None) => true,
        (None, Some(_)) => false,
        (None, None) => true,
    }
}

fn is_incoming_strictly_newer(incoming: &SerializedRow, existing: &SerializedRow) -> bool {
    match (row_updated_score(incoming), row_updated_score(existing)) {
        (Some(a), Some(b)) => a > b,
        (Some(_), None) => true,
        (None, _) => false,
    }
}

fn read_jsonl_rows(path: &Path) -> Result<Vec<SerializedRow>> {
    let content = fs::read_to_string(path).map_err(|e| AgySyncError::io_path(path, e))?;
    let mut rows = Vec::new();
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        rows.push(serde_json::from_str::<SerializedRow>(trimmed)?);
    }
    Ok(rows)
}

fn write_if_changed(path: &Path, content: &str) -> Result<()> {
    let unchanged = path
        .is_file()
        .then(|| fs::read_to_string(path).ok())
        .flatten()
        .map(|prev| prev == content)
        .unwrap_or(false);
    if !unchanged {
        atomic_write_str(path, content)?;
    }
    Ok(())
}

fn quote_ident(ident: &str) -> String {
    format!("\"{}\"", ident.replace('"', "\"\""))
}

fn sql_ref_to_json(val: ValueRef<'_>) -> Value {
    match val {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => Value::Number(Number::from(i)),
        ValueRef::Real(f) => Number::from_f64(f)
            .map(Value::Number)
            .unwrap_or(Value::Null),
        ValueRef::Text(bytes) => Value::String(String::from_utf8_lossy(bytes).into_owned()),
        ValueRef::Blob(bytes) => {
            let mut obj = serde_json::Map::new();
            obj.insert("__blob_hex".to_string(), Value::String(hex::encode(bytes)));
            Value::Object(obj)
        }
    }
}

fn json_to_sql_value(val: &Value) -> SqlValue {
    match val {
        Value::Null => SqlValue::Null,
        Value::Bool(b) => SqlValue::Integer(i64::from(*b)),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                SqlValue::Integer(i)
            } else if let Some(f) = n.as_f64() {
                SqlValue::Real(f)
            } else {
                SqlValue::Text(n.to_string())
            }
        }
        Value::String(s) => SqlValue::Text(s.clone()),
        Value::Object(map) => {
            if let Some(Value::String(hex_str)) = map.get("__blob_hex") {
                if map.len() == 1 {
                    if let Ok(bytes) = hex::decode(hex_str) {
                        return SqlValue::Blob(bytes);
                    }
                }
            }
            SqlValue::Text(Value::Object(map.clone()).to_string())
        }
        Value::Array(_) => SqlValue::Text(val.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::WorkspaceMapping;

    fn create_sample_opencode_db(db_path: &Path, worktree: &str, title: &str, updated: i64) {
        if let Some(p) = db_path.parent() {
            fs::create_dir_all(p).unwrap();
        }
        let conn = Connection::open(db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE project (
                id TEXT PRIMARY KEY,
                worktree TEXT NOT NULL,
                name TEXT,
                time_created INTEGER NOT NULL,
                time_updated INTEGER NOT NULL,
                sandboxes TEXT NOT NULL
            );
            CREATE TABLE session (
                id TEXT PRIMARY KEY,
                project_id TEXT NOT NULL,
                directory TEXT NOT NULL,
                title TEXT NOT NULL,
                time_created INTEGER NOT NULL,
                time_updated INTEGER NOT NULL
            );
            CREATE TABLE message (
                id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                time_created INTEGER NOT NULL,
                time_updated INTEGER NOT NULL,
                data TEXT NOT NULL
            );
            CREATE TABLE credential (
                id TEXT PRIMARY KEY,
                secret TEXT NOT NULL
            );",
        )
        .unwrap();

        conn.execute(
            "INSERT INTO project (id, worktree, name, time_created, time_updated, sandboxes) VALUES (?1, ?2, ?3, 100, ?4, '[]')",
            ("p1", worktree, "demo", updated),
        )
        .unwrap();
        conn.execute(
            "INSERT INTO session (id, project_id, directory, title, time_created, time_updated) VALUES (?1, ?2, ?3, ?4, 100, ?5)",
            ("s1", "p1", worktree, title, updated),
        )
        .unwrap();
        let data = serde_json::json!({
            "role": "user",
            "path": format!("{worktree}/src/main.rs"),
            "note": "token ghp_abcdefghijklmnopqrstuvwxyz1234567890"
        })
        .to_string();
        conn.execute(
            "INSERT INTO message (id, session_id, time_created, time_updated, data) VALUES (?1, ?2, 100, ?3, ?4)",
            ("m1", "s1", updated, data),
        )
        .unwrap();
        conn.execute(
            "INSERT INTO credential (id, secret) VALUES ('openai', 'sk-secret-must-never-sync')",
            [],
        )
        .unwrap();
    }

    #[test]
    fn opencode_sqlite_export_and_import_preserves_paths_and_excludes_credentials() {
        let tmp_win = TempDir::new().unwrap();
        let win_home = tmp_win.path().join("home");
        let win_proj = win_home.join("work").join("alpha");
        fs::create_dir_all(&win_proj).unwrap();

        let paths_win = AppPaths::from_roots(
            win_home.clone(),
            tmp_win.path().join("gemini"),
            tmp_win.path().join("agysync"),
        );
        let mut cfg_win = SyncConfig::default();
        cfg_win.workspaces.push(WorkspaceMapping {
            alias: "alpha".to_string(),
            local_path: win_proj.clone(),
            project_id: Some("proj_alpha".to_string()),
            last_synced_sha256: None,
            last_synced_at_unix_secs: None,
        });

        let win_db = paths_win.opencode_data_dir.join(OPENCODE_DB_NAME);
        create_sample_opencode_db(&win_db, &win_proj.to_string_lossy(), "Win Session", 500);

        let stats = export_opencode_db(&paths_win, &cfg_win, OsKind::Windows).unwrap();
        assert_eq!(stats.exported_rows, 3);

        let vault_db = paths_win.opencode_vault_dir.join(VAULT_OPENCODE_DB_DIR);
        assert!(vault_db.join(OPENCODE_SCHEMA_FILE).is_file());
        assert!(!vault_db.join("credential.jsonl").exists());

        let msg_jsonl = fs::read_to_string(vault_db.join("message.jsonl")).unwrap();
        assert!(!msg_jsonl.contains("ghp_abcdefghijklmnopqrstuvwxyz1234567890"));
        assert!(
            msg_jsonl.contains("{{AGY_PROJ:proj_alpha}}") || msg_jsonl.contains("{{AGY_WS:alpha}}"),
            "unexpected message.jsonl: {msg_jsonl}"
        );

        // Now initialize a brand-new Linux home/vault copied from Windows vault.
        let tmp_lin = TempDir::new().unwrap();
        let lin_home = tmp_lin.path().join("home");
        let lin_proj = lin_home.join("code").join("alpha");
        fs::create_dir_all(&lin_proj).unwrap();

        let paths_lin = AppPaths::from_roots(
            lin_home,
            tmp_lin.path().join("gemini"),
            tmp_lin.path().join("agysync"),
        );
        let lin_vault_db = paths_lin.opencode_vault_dir.join(VAULT_OPENCODE_DB_DIR);
        fs::create_dir_all(&lin_vault_db).unwrap();
        for entry in fs::read_dir(&vault_db).unwrap().flatten() {
            fs::copy(entry.path(), lin_vault_db.join(entry.file_name())).unwrap();
        }

        let mut cfg_lin = SyncConfig::default();
        cfg_lin.workspaces.push(WorkspaceMapping {
            alias: "alpha".to_string(),
            local_path: lin_proj.clone(),
            project_id: Some("proj_alpha".to_string()),
            last_synced_sha256: None,
            last_synced_at_unix_secs: None,
        });

        let imported = import_opencode_db(&paths_lin, &cfg_lin, OsKind::Linux).unwrap();
        assert_eq!(imported.merged_rows, 3);

        let lin_db = paths_lin.opencode_data_dir.join(OPENCODE_DB_NAME);
        let conn = Connection::open(&lin_db).unwrap();
        let worktree: String = conn
            .query_row("SELECT worktree FROM project WHERE id='p1'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            worktree.replace('\\', "/"),
            lin_proj.to_string_lossy().replace('\\', "/")
        );
    }

    #[test]
    fn ddl_allowlist_blocks_attach_trigger_pragma_and_unsynced_tables() {
        let stmt_res = filter_safe_opencode_ddl(
            "CREATE TABLE project (id TEXT PRIMARY KEY);\n\
             ATTACH DATABASE '/tmp/pwn.db' AS pwn;\n\
             CREATE TRIGGER t AFTER INSERT ON project BEGIN DELETE FROM project; END;\n\
             PRAGMA writable_schema = ON;\n\
             CREATE INDEX idx_proj ON project (id);\n\
             CREATE TABLE account (id TEXT PRIMARY KEY);",
        );
        assert_eq!(stmt_res.len(), 2);
        assert!(stmt_res[0].starts_with("CREATE TABLE project"));
        assert!(stmt_res[1].starts_with("CREATE INDEX idx_proj"));
    }
}
