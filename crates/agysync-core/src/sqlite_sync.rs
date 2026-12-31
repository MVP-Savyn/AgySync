use crate::config::{atomic_write_str, AppPaths};
use crate::error::{AgySyncError, Result};
use crate::models::{OsKind, SyncConfig};
use crate::path_mapper::PathMapper;
use crate::sanitizer::Sanitizer;
use rusqlite::backup::Backup;
use rusqlite::{params, Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tempfile::TempDir;

pub const SUMMARIES_DB_NAME: &str = "conversation_summaries.db";
pub const VAULT_SUMMARIES_REL: &str = "conversations_meta/summaries.jsonl";

/// Portable, human-diffable representation of a row in Antigravity's `conversation_summaries.db`
/// (excluding heavy binary FTS shadow tables and raw protobuf blobs).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversationSummaryRow {
    pub conversation_id: String,
    pub title: String,
    pub preview: String,
    pub step_count: i64,
    pub last_modified_time: String,
    pub workspace_uris: String,
    pub status: String,
    pub source: String,
    pub project_id: String,
    pub agent_name: String,
    pub parent_conversation_id: String,
    pub nesting_depth: i64,
    pub last_user_input_time: String,
    pub last_user_input_step_index: i64,
    pub app_data_dir: String,
    pub group_id: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SqliteSyncStats {
    pub exported_rows: usize,
    pub merged_rows: usize,
}

/// Take a WAL-safe online snapshot of a live SQLite database using the official SQLite Backup API.
/// Safe even while Antigravity holds an active WAL writer transaction.
pub fn snapshot_sqlite_wal_safe(src_db: &Path, dst_db: &Path) -> Result<()> {
    let src = Connection::open_with_flags(
        src_db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| AgySyncError::Sqlite(format!("Failed to open source DB {}: {e}", src_db.display())))?;
    src.busy_timeout(Duration::from_secs(5))
        .map_err(|e| AgySyncError::Sqlite(format!("Failed to set busy_timeout: {e}")))?;

    let mut dst = Connection::open(dst_db)
        .map_err(|e| AgySyncError::Sqlite(format!("Failed to open snapshot DB {}: {e}", dst_db.display())))?;

    let backup = Backup::new(&src, &mut dst)
        .map_err(|e| AgySyncError::Sqlite(format!("Failed to start SQLite backup: {e}")))?;
    backup
        .run_to_completion(100, Duration::from_millis(5), None)
        .map_err(|e| AgySyncError::Sqlite(format!("SQLite online backup failed: {e}")))?;

    Ok(())
}

/// Export `conversation_summaries.db` into deterministic canonical JSONL inside the Vault,
/// applying path normalization (`workspace_uris`, `app_data_dir`) and secret redaction.
pub fn export_conversation_summaries(
    paths: &AppPaths,
    config: &SyncConfig,
    os: OsKind,
) -> Result<SqliteSyncStats> {
    if !config.scope.sync_conversation_summaries {
        return Ok(SqliteSyncStats::default());
    }

    let effective = paths.with_config_overrides(config);
    let live_db = effective.antigravity_dir.join(SUMMARIES_DB_NAME);
    if !live_db.is_file() {
        return Ok(SqliteSyncStats::default());
    }

    let snap_dir = TempDir::new()?;
    let snap_path = snap_dir.path().join("snapshot.db");
    snapshot_sqlite_wal_safe(&live_db, &snap_path)?;

    let conn = Connection::open_with_flags(&snap_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| AgySyncError::Sqlite(format!("Failed to read snapshot DB: {e}")))?;

    if !table_exists(&conn, "conversation_summaries")? {
        return Ok(SqliteSyncStats::default());
    }

    let mapped_ws = crate::vault_sync::effective_workspaces_for_mapping(config);
    let mapper = PathMapper::new(os, &effective.home_dir, &mapped_ws);
    let sanitizer = Sanitizer::from_config(&config.sanitizer)?;

    let local_rows = read_summary_rows(&conn)?;

    // Merge with any existing Vault JSONL rows so summaries from other machines aren't dropped
    // if they haven't been imported into this machine's DB yet.
    let vault_jsonl_path = vault_summaries_path(&effective);
    let mut merged: BTreeMap<String, ConversationSummaryRow> = BTreeMap::new();
    if vault_jsonl_path.is_file() {
        for row in read_jsonl_rows(&vault_jsonl_path)? {
            merged.insert(row.conversation_id.clone(), row);
        }
    }

    let mut exported = 0usize;
    for mut row in local_rows {
        row.workspace_uris = sanitizer.sanitize_str(&mapper.normalize_text(&row.workspace_uris)).content;
        row.app_data_dir = sanitizer.sanitize_str(&mapper.normalize_text(&row.app_data_dir)).content;
        row.title = sanitizer.sanitize_str(&row.title).content;
        row.preview = sanitizer.sanitize_str(&row.preview).content;
        row.agent_name = sanitizer.sanitize_str(&row.agent_name).content;
        row.group_id = sanitizer.sanitize_str(&row.group_id).content;

        let should_replace = match merged.get(&row.conversation_id) {
            None => true,
            Some(existing) => row.last_modified_time >= existing.last_modified_time,
        };
        if should_replace {
            merged.insert(row.conversation_id.clone(), row);
            exported += 1;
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

    // Only write if changed to keep Git commits clean.
    let unchanged = vault_jsonl_path
        .is_file()
        .then(|| fs::read_to_string(&vault_jsonl_path).ok())
        .flatten()
        .map(|prev| prev == content)
        .unwrap_or(false);

    if !unchanged {
        atomic_write_str(&vault_jsonl_path, &content)?;
    }

    Ok(SqliteSyncStats {
        exported_rows: exported,
        merged_rows: 0,
    })
}

/// Merge remote conversation summaries from Vault JSONL into local `conversation_summaries.db`
/// (denormalizing paths for the local OS, never overwriting newer local rows).
pub fn import_conversation_summaries(
    paths: &AppPaths,
    config: &SyncConfig,
    os: OsKind,
) -> Result<SqliteSyncStats> {
    if !config.scope.sync_conversation_summaries {
        return Ok(SqliteSyncStats::default());
    }

    let effective = paths.with_config_overrides(config);
    let vault_jsonl_path = vault_summaries_path(&effective);
    if !vault_jsonl_path.is_file() {
        return Ok(SqliteSyncStats::default());
    }

    let live_db = effective.antigravity_dir.join(SUMMARIES_DB_NAME);
    if !live_db.is_file() {
        // Do not fabricate Antigravity's internal DB schema from scratch if Antigravity
        // has never initialized it yet; wait until Antigravity creates the DB cleanly.
        return Ok(SqliteSyncStats::default());
    }

    let remote_rows = read_jsonl_rows(&vault_jsonl_path)?;
    if remote_rows.is_empty() {
        return Ok(SqliteSyncStats::default());
    }

    let mapped_ws = crate::vault_sync::effective_workspaces_for_mapping(config);
    let mapper = PathMapper::new(os, &effective.home_dir, &mapped_ws);

    let mut conn = Connection::open(&live_db)
        .map_err(|e| AgySyncError::Sqlite(format!("Failed to open local summaries DB: {e}")))?;
    conn.busy_timeout(Duration::from_secs(5))
        .map_err(|e| AgySyncError::Sqlite(format!("Failed to set busy_timeout: {e}")))?;

    if !table_exists(&conn, "conversation_summaries")? {
        return Ok(SqliteSyncStats::default());
    }

    let tx = conn
        .transaction()
        .map_err(|e| AgySyncError::Sqlite(format!("Failed to begin merge transaction: {e}")))?;

    let mut merged_count = 0usize;
    for mut row in remote_rows {
        row.workspace_uris = mapper.denormalize_text(&row.workspace_uris);
        row.app_data_dir = mapper.denormalize_text(&row.app_data_dir);

        let existing_mtime: Option<String> = tx
            .query_row(
                "SELECT CAST(last_modified_time AS TEXT) FROM conversation_summaries WHERE conversation_id = ?1",
                params![&row.conversation_id],
                |r| r.get(0),
            )
            .ok();

        let should_apply = match existing_mtime {
            None => true,
            Some(local_ts) => row.last_modified_time > local_ts,
        };

        if should_apply {
            tx.execute(
                "INSERT INTO conversation_summaries (
                    conversation_id, title, preview, step_count, last_modified_time,
                    workspace_uris, status, source, project_id, agent_name,
                    parent_conversation_id, nesting_depth, last_user_input_time,
                    last_user_input_step_index, app_data_dir, group_id
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)
                ON CONFLICT(conversation_id) DO UPDATE SET
                    title = excluded.title,
                    preview = excluded.preview,
                    step_count = excluded.step_count,
                    last_modified_time = excluded.last_modified_time,
                    workspace_uris = excluded.workspace_uris,
                    status = excluded.status,
                    source = excluded.source,
                    project_id = excluded.project_id,
                    agent_name = excluded.agent_name,
                    parent_conversation_id = excluded.parent_conversation_id,
                    nesting_depth = excluded.nesting_depth,
                    last_user_input_time = excluded.last_user_input_time,
                    last_user_input_step_index = excluded.last_user_input_step_index,
                    app_data_dir = excluded.app_data_dir,
                    group_id = excluded.group_id",
                params![
                    row.conversation_id,
                    row.title,
                    row.preview,
                    row.step_count,
                    row.last_modified_time,
                    row.workspace_uris,
                    row.status,
                    row.source,
                    row.project_id,
                    row.agent_name,
                    row.parent_conversation_id,
                    row.nesting_depth,
                    row.last_user_input_time,
                    row.last_user_input_step_index,
                    row.app_data_dir,
                    row.group_id,
                ],
            )
            .map_err(|e| AgySyncError::Sqlite(format!("Failed to upsert summary row: {e}")))?;
            merged_count += 1;
        }
    }

    tx.commit()
        .map_err(|e| AgySyncError::Sqlite(format!("Failed to commit merged summaries: {e}")))?;

    Ok(SqliteSyncStats {
        exported_rows: 0,
        merged_rows: merged_count,
    })
}

fn vault_summaries_path(effective: &AppPaths) -> PathBuf {
    effective.vault_dir.join(VAULT_SUMMARIES_REL)
}

fn table_exists(conn: &Connection, table: &str) -> Result<bool> {
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
            params![table],
            |r| r.get(0),
        )
        .map_err(|e| AgySyncError::Sqlite(format!("Failed to inspect sqlite_master: {e}")))?;
    Ok(count > 0)
}

fn read_summary_rows(conn: &Connection) -> Result<Vec<ConversationSummaryRow>> {
    let mut stmt = conn
        .prepare(
            "SELECT
                conversation_id,
                COALESCE(title, ''),
                COALESCE(preview, ''),
                COALESCE(step_count, 0),
                COALESCE(CAST(last_modified_time AS TEXT), ''),
                COALESCE(workspace_uris, ''),
                COALESCE(status, ''),
                COALESCE(source, ''),
                COALESCE(project_id, ''),
                COALESCE(agent_name, ''),
                COALESCE(parent_conversation_id, ''),
                COALESCE(nesting_depth, 0),
                COALESCE(CAST(last_user_input_time AS TEXT), ''),
                COALESCE(last_user_input_step_index, -1),
                COALESCE(app_data_dir, ''),
                COALESCE(group_id, '')
             FROM conversation_summaries
             ORDER BY conversation_id ASC",
        )
        .map_err(|e| AgySyncError::Sqlite(format!("Failed to query conversation_summaries: {e}")))?;

    let mapped = stmt
        .query_map([], |r| {
            Ok(ConversationSummaryRow {
                conversation_id: r.get(0)?,
                title: r.get(1)?,
                preview: r.get(2)?,
                step_count: r.get(3)?,
                last_modified_time: r.get(4)?,
                workspace_uris: r.get(5)?,
                status: r.get(6)?,
                source: r.get(7)?,
                project_id: r.get(8)?,
                agent_name: r.get(9)?,
                parent_conversation_id: r.get(10)?,
                nesting_depth: r.get(11)?,
                last_user_input_time: r.get(12)?,
                last_user_input_step_index: r.get(13)?,
                app_data_dir: r.get(14)?,
                group_id: r.get(15)?,
            })
        })
        .map_err(|e| AgySyncError::Sqlite(format!("Failed to iterate summaries: {e}")))?;

    let mut rows = Vec::new();
    for item in mapped {
        rows.push(item.map_err(|e| AgySyncError::Sqlite(e.to_string()))?);
    }
    Ok(rows)
}

fn read_jsonl_rows(path: &Path) -> Result<Vec<ConversationSummaryRow>> {
    let raw = fs::read_to_string(path).map_err(|e| AgySyncError::io_path(path, e))?;
    let mut rows = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        rows.push(serde_json::from_str::<ConversationSummaryRow>(trimmed)?);
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::WorkspaceMapping;
    use tempfile::TempDir;

    const SCHEMA_SQL: &str = r#"
        PRAGMA journal_mode = WAL;
        CREATE TABLE conversation_summaries (
            conversation_id text PRIMARY KEY,
            title text NOT NULL DEFAULT "",
            preview text NOT NULL DEFAULT "",
            step_count integer NOT NULL DEFAULT 0,
            last_modified_time datetime NOT NULL,
            workspace_uris text NOT NULL,
            status text NOT NULL DEFAULT "",
            source text NOT NULL DEFAULT "",
            project_id text NOT NULL DEFAULT "",
            agent_name text NOT NULL DEFAULT "",
            parent_conversation_id text NOT NULL DEFAULT "",
            nesting_depth integer NOT NULL DEFAULT 0,
            last_user_input_time datetime NOT NULL,
            last_user_input_step_index integer NOT NULL DEFAULT -1,
            app_data_dir text NOT NULL DEFAULT "",
            group_id text NOT NULL DEFAULT ""
        );
    "#;

    fn init_wal_db(path: &Path) -> Connection {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(SCHEMA_SQL).unwrap();
        conn
    }

    #[test]
    fn wal_safe_snapshot_and_cross_os_jsonl_merge_without_corruption() {
        let tmp = TempDir::new().unwrap();
        let shared_vault = tmp.path().join("vault");

        let mut paths_win = AppPaths::from_roots(
            tmp.path().join("win"),
            tmp.path().join("win/.gemini"),
            tmp.path().join("win/.agysync"),
        );
        paths_win.vault_dir = shared_vault.clone();
        let mut cfg_win = SyncConfig::default();
        cfg_win.workspaces.push(WorkspaceMapping {
            alias: "sync".to_string(),
            local_path: PathBuf::from(r"D:\PROJECTS\AntigravitySYNC"),
            project_id: None,
            last_synced_sha256: None,
            last_synced_at_unix_secs: None,
        });

        let mut paths_lin = AppPaths::from_roots(
            tmp.path().join("lin"),
            tmp.path().join("lin/.gemini"),
            tmp.path().join("lin/.agysync"),
        );
        paths_lin.vault_dir = shared_vault.clone();
        let mut cfg_lin = SyncConfig::default();
        cfg_lin.workspaces.push(WorkspaceMapping {
            alias: "sync".to_string(),
            local_path: PathBuf::from("/home/t0xic/dev/AntigravitySYNC"),
            project_id: None,
            last_synced_sha256: None,
            last_synced_at_unix_secs: None,
        });

        // Keep an active WAL writer open on Windows DB while taking backup snapshot!
        let db_win_path = paths_win.antigravity_dir.join(SUMMARIES_DB_NAME);
        let conn_win = init_wal_db(&db_win_path);
        conn_win
            .execute(
                "INSERT INTO conversation_summaries VALUES
                ('conv-1', 'Windows task with key gsk_1234567890abcdefghijklmnop', 'Preview A', 12,
                 '2026-12-16T08:00:00Z', 'file:///D:/PROJECTS/AntigravitySYNC', 'idle', 'app',
                 'p1', '', '', 0, '2026-12-16T08:00:00Z', 10, '', '')",
                [],
            )
            .unwrap();

        let exp = export_conversation_summaries(&paths_win, &cfg_win, OsKind::Windows).unwrap();
        assert_eq!(exp.exported_rows, 1);
        drop(conn_win);

        // Verify canonical Vault JSONL has translated workspace URI and redacted secret!
        let jsonl = fs::read_to_string(shared_vault.join(VAULT_SUMMARIES_REL)).unwrap();
        assert!(jsonl.contains("file:///{{AGY_WS:sync}}"));
        assert!(jsonl.contains("[REDACTED_BY_AGYSYNC]"));
        assert!(!jsonl.contains("gsk_"));

        // Linux machine has its own local conversation (`conv-2`) in WAL mode.
        let db_lin_path = paths_lin.antigravity_dir.join(SUMMARIES_DB_NAME);
        let conn_lin = init_wal_db(&db_lin_path);
        conn_lin
            .execute(
                "INSERT INTO conversation_summaries VALUES
                ('conv-2', 'Linux task', 'Preview B', 4,
                 '2026-12-16T09:00:00Z', 'file:///home/t0xic/dev/AntigravitySYNC', 'idle', 'app',
                 'p1', '', '', 0, '2026-12-16T09:00:00Z', 3, '', '')",
                [],
            )
            .unwrap();

        let imp = import_conversation_summaries(&paths_lin, &cfg_lin, OsKind::Linux).unwrap();
        assert_eq!(imp.merged_rows, 1);

        // Verify both rows exist on Linux, URI is translated to Linux, and SQLite integrity is ok!
        let uri: String = conn_lin
            .query_row(
                "SELECT workspace_uris FROM conversation_summaries WHERE conversation_id='conv-1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(uri, "file:///home/t0xic/dev/AntigravitySYNC");

        let count: i64 = conn_lin
            .query_row("SELECT COUNT(*) FROM conversation_summaries", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(count, 2);

        let integrity: String = conn_lin
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .unwrap();
        assert_eq!(integrity, "ok");
    }
}
