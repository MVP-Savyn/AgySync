use crate::config::AppPaths;
use crate::error::Result;
use crate::models::{DiscoveredProject, SyncConfig, TransfersManifest};
use crate::opencode::sqlite_sync::{table_exists, OPENCODE_DB_NAME};
use crate::path_mapper::PathMapper;
use crate::projects::discovery::{
    inspect_candidate_dirs, is_reasonable_project_dir, looks_like_project_root,
    normalize_existing_dir, ProjectDiscoveryOptions,
};
use crate::sqlite_sync::snapshot_sqlite_wal_safe;
use rusqlite::{Connection, OpenFlags};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use tempfile::TempDir;

/// Discover local OpenCode projects recorded in `opencode.db` (`project.worktree`,
/// `session.directory`, `session_v2.directory`/`path`) plus workspaces explicitly present in the
/// `OpenSync` transfers manifest, while strictly keeping Antigravity-only projects isolated.
pub fn discover_opencode_projects(
    paths: &AppPaths,
    config: &SyncConfig,
    transfers: Option<&TransfersManifest>,
    opts: &ProjectDiscoveryOptions,
) -> Result<Vec<DiscoveredProject>> {
    let effective = paths
        .for_session(crate::models::AppSessionKind::OpenCode)
        .with_config_overrides(config);

    let mut candidate_paths: BTreeSet<PathBuf> = BTreeSet::new();

    // 1. Live `opencode.db` snapshot (safe even when OpenCode has WAL open).
    let live_db = effective.opencode_data_dir.join(OPENCODE_DB_NAME);
    if live_db.is_file() {
        if let Ok(snap_dir) = TempDir::new() {
            let snap_path = snap_dir.path().join("discovery.db");
            if snapshot_sqlite_wal_safe(&live_db, &snap_path).is_ok() {
                if let Ok(conn) =
                    Connection::open_with_flags(&snap_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
                {
                    collect_paths_from_opencode_db(&conn, &effective, &mut candidate_paths);
                }
            }
        }
    }

    // 2. Workspaces that already belong to an OpenCode bundle in `OpenSync`'s transfers manifest.
    if let Some(manifest) = transfers {
        let open_ids: BTreeSet<&str> = manifest
            .bundles
            .values()
            .map(|b| b.project_id.as_str())
            .collect();
        for ws in &config.workspaces {
            let matches_open = ws
                .project_id
                .as_deref()
                .map(|id| open_ids.contains(id))
                .unwrap_or(false);
            if matches_open && ws.local_path.is_dir() && is_reasonable_project_dir(&ws.local_path, &effective) {
                candidate_paths.insert(normalize_existing_dir(&ws.local_path));
            }
        }
    }

    // 3. Previously synced OpenCode vault `project.jsonl` entries mapped back to local OS paths.
    let vault_project_jsonl = effective
        .vault_dir
        .join("opencode_db")
        .join("project.jsonl");
    if vault_project_jsonl.is_file() {
        if let Ok(raw) = std::fs::read_to_string(&vault_project_jsonl) {
            let mapped_ws = crate::vault_sync::effective_workspaces_for_mapping(config);
            let mapper = PathMapper::new(
                crate::models::OsKind::current(),
                &effective.home_dir,
                &mapped_ws,
            );
            for line in raw.lines() {
                if let Ok(val) = serde_json::from_str::<serde_json::Value>(line) {
                    if val.get("id").and_then(|v| v.as_str()) == Some("global") {
                        continue;
                    }
                    if val
                        .get("time_archived")
                        .and_then(|v| v.as_i64())
                        .map(|t| t > 0)
                        .unwrap_or(false)
                    {
                        continue;
                    }
                    if let Some(wt) = val.get("worktree").and_then(|v| v.as_str()) {
                        let local = mapper.denormalize_text(wt);
                        maybe_insert_candidate(
                            Path::new(&local),
                            &effective,
                            &mut candidate_paths,
                            false,
                        );
                    }
                }
            }
        }
    }

    inspect_candidate_dirs(candidate_paths, config, transfers, opts)
}

fn table_has_column(conn: &Connection, table: &str, column: &str) -> bool {
    let sql = format!("PRAGMA table_info({table})");
    let Ok(mut stmt) = conn.prepare(&sql) else {
        return false;
    };
    let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(1)) else {
        return false;
    };
    for name in rows.flatten() {
        if name.eq_ignore_ascii_case(column) {
            return true;
        }
    }
    false
}

fn collect_paths_from_opencode_db(
    conn: &Connection,
    effective: &AppPaths,
    out: &mut BTreeSet<PathBuf>,
) {
    // 1. Primary source of truth: OpenCode's `project` table (excluding `global` and archived rows).
    //    Explicitly registered OpenCode projects do not need `.git`/`package.json` markers as long
    //    as they are safe user project folders (never `/`, `C:\`, `HOME`, `AppData`, `.config/opencode`).
    if table_exists(conn, "project").unwrap_or(false) {
        let has_archived = table_has_column(conn, "project", "time_archived");
        let sql = if has_archived {
            "SELECT worktree FROM project WHERE id != 'global' AND worktree IS NOT NULL AND worktree != '' AND time_archived IS NULL"
        } else {
            "SELECT worktree FROM project WHERE id != 'global' AND worktree IS NOT NULL AND worktree != ''"
        };
        if let Ok(mut stmt) = conn.prepare(sql) {
            if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
                for raw in rows.flatten() {
                    maybe_insert_candidate(Path::new(raw.trim()), effective, out, false);
                }
            }
        }
    }

    // 2. Secondary fallback: active non-global sessions that point to real project roots.
    for (table, col) in [
        ("session", "directory"),
        ("session_v2", "directory"),
        ("session_v2", "path"),
    ] {
        if !table_exists(conn, table).unwrap_or(false) || !table_has_column(conn, table, col) {
            continue;
        }
        let mut clauses = vec![format!("{col} IS NOT NULL"), format!("{col} != ''")];
        if table_has_column(conn, table, "project_id") {
            clauses.push("project_id != 'global'".to_string());
        }
        if table_has_column(conn, table, "time_archived") {
            clauses.push("time_archived IS NULL".to_string());
        }
        let sql = format!("SELECT DISTINCT {col} FROM {table} WHERE {}", clauses.join(" AND "));
        if let Ok(mut stmt) = conn.prepare(&sql) {
            if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
                for raw in rows.flatten() {
                    maybe_insert_candidate(Path::new(raw.trim()), effective, out, true);
                }
            }
        }
    }
}

fn maybe_insert_candidate(
    path: &Path,
    effective: &AppPaths,
    out: &mut BTreeSet<PathBuf>,
    require_project_markers: bool,
) {
    if !path.is_dir() || !is_reasonable_project_dir(path, effective) {
        return;
    }
    if !require_project_markers || looks_like_project_root(path) {
        out.insert(normalize_existing_dir(path));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::WorkspaceMapping;

    #[test]
    fn discover_opencode_projects_isolates_from_antigravity_and_finds_sqlite_worktrees() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let paths = AppPaths::from_roots(
            home.clone(),
            tmp.path().join("gemini"),
            tmp.path().join("agysync"),
        );

        let agy_only_dir = home.join("agy_only");
        std::fs::create_dir_all(&agy_only_dir).unwrap();
        std::fs::write(agy_only_dir.join("Cargo.toml"), "[package]\nname=\"agy\"").unwrap();

        let oc_dir = home.join("oc_proj");
        std::fs::create_dir_all(&oc_dir).unwrap();
        std::fs::write(oc_dir.join("package.json"), "{\"name\":\"oc\"}").unwrap();

        // Populate live opencode.db with `oc_proj` ONLY.
        std::fs::create_dir_all(&paths.opencode_data_dir).unwrap();
        let db = paths.opencode_data_dir.join(OPENCODE_DB_NAME);
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE project (id TEXT PRIMARY KEY, worktree TEXT NOT NULL);
             CREATE TABLE session (id TEXT PRIMARY KEY, project_id TEXT NOT NULL, directory TEXT NOT NULL);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO project (id, worktree) VALUES ('p1', ?1)",
            [oc_dir.to_string_lossy().as_ref()],
        )
        .unwrap();

        let mut cfg = SyncConfig::default();
        cfg.workspaces.push(WorkspaceMapping {
            alias: "agy_only".to_string(),
            local_path: agy_only_dir,
            project_id: Some("proj_agy_only".to_string()),
            last_synced_sha256: None,
            last_synced_at_unix_secs: None,
        });

        let found = discover_opencode_projects(
            &paths,
            &cfg,
            None,
            &ProjectDiscoveryOptions::default(),
        )
        .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "oc_proj");
    }

    #[test]
    fn discover_opencode_projects_skips_archived_global_and_config_dirs_but_keeps_plain_projects() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let paths = AppPaths::from_roots(
            home.clone(),
            tmp.path().join("gemini"),
            tmp.path().join("agysync"),
        );

        let plain_proj = home.join("my_plain_opencode_proj");
        std::fs::create_dir_all(&plain_proj).unwrap();
        std::fs::write(plain_proj.join("notes.txt"), "hello").unwrap();

        let archived_proj = home.join("archived_proj");
        std::fs::create_dir_all(&archived_proj).unwrap();
        std::fs::write(archived_proj.join("package.json"), "{}").unwrap();

        std::fs::create_dir_all(&paths.opencode_config_dir).unwrap();
        std::fs::create_dir_all(&paths.opencode_data_dir).unwrap();
        let db = paths.opencode_data_dir.join(OPENCODE_DB_NAME);
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE project (id TEXT PRIMARY KEY, worktree TEXT NOT NULL, time_archived INTEGER);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO project (id, worktree, time_archived) VALUES ('global', '/', NULL)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO project (id, worktree, time_archived) VALUES ('p_home', ?1, NULL)",
            [home.to_string_lossy().as_ref()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO project (id, worktree, time_archived) VALUES ('p_cfg', ?1, NULL)",
            [paths.opencode_config_dir.to_string_lossy().as_ref()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO project (id, worktree, time_archived) VALUES ('p_arch', ?1, 1797514249517)",
            [archived_proj.to_string_lossy().as_ref()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO project (id, worktree, time_archived) VALUES ('p_plain', ?1, NULL)",
            [plain_proj.to_string_lossy().as_ref()],
        )
        .unwrap();

        let found = discover_opencode_projects(
            &paths,
            &SyncConfig::default(),
            None,
            &ProjectDiscoveryOptions::default(),
        )
        .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "my_plain_opencode_proj");
    }
}
