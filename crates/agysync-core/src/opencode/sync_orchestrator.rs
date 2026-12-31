use crate::config::{atomic_write_bytes, atomic_write_str, AppPaths};
use crate::error::{AgySyncError, Result};
use crate::exclusions::vault_gitignore_content;
use crate::git_engine::{GitEngine, PullOutcome, PushOutcome};
use crate::locking::SyncLock;
use crate::logging::append_log;
use crate::manifest::{
    file_mtime_unix_secs, load_state, manifest_entry_from_bytes, save_state, sha256_bytes,
};
use crate::models::{AppSessionKind, ConflictRecord, OsKind, SyncConfig, SyncReport, SyncState, TrayHealth};
use crate::opencode::sqlite_sync::{export_opencode_db, import_opencode_db};
use crate::path_mapper::PathMapper;
use crate::sanitizer::Sanitizer;
use crate::vault_sync::Clock;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;
use walkdir::WalkDir;

const MAX_STORAGE_FILE_BYTES: u64 = 10 * 1024 * 1024;
const EXCLUDED_CONFIG_DIRS: &[&str] = &[
    "node_modules",
    ".git",
    ".cache",
    "cache",
    "log",
    "logs",
    "tmp",
    ".temp",
];
const EXCLUDED_SENSITIVE_FILES: &[&str] = &[
    "auth.json",
    "account.json",
    "credentials.json",
    "bun.lockb",
    ".env",
];

/// Synchronizes OpenCode configuration (`~/.config/opencode/`), safe session diffs
/// (`~/.local/share/opencode/storage/session_diff/`), and sanitized SQLite tables (`opencode.db`)
/// inside the isolated `~/.agysync/opensync-vault` on branch `OpenSync`.
pub struct OpenCodeSyncOrchestrator;

impl OpenCodeSyncOrchestrator {
    pub fn pull(
        paths: &AppPaths,
        config: &SyncConfig,
        os: OsKind,
        token: Option<&str>,
        lock_timeout: Duration,
        clock: &dyn Clock,
    ) -> Result<SyncReport> {
        let effective = paths
            .for_session(AppSessionKind::OpenCode)
            .with_config_overrides(config);
        if config.paused || !config.opencode.enabled {
            return Ok(SyncReport::default());
        }

        let branch = config.branch_for(AppSessionKind::OpenCode);
        let _lock = SyncLock::acquire_with_timeout(&effective, lock_timeout)?;
        let mut state = load_state(&effective)?;
        state.health = TrayHealth::Syncing;
        let _ = save_state(&effective, &state);

        let git = GitEngine::new(&effective.vault_dir);
        git.ensure_initialized(branch, config.git.remote_url.as_deref())?;

        let mut warnings = Vec::new();
        let mut offline = false;
        let host = hostname_fallback();

        match git.pull_rebase(branch, &host, clock, token)? {
            PullOutcome::UpToDateOrPulled | PullOutcome::NoRemote | PullOutcome::RemoteEmpty => {}
            PullOutcome::OfflineOrFailed(reason) => {
                offline = true;
                append_log(&effective, "WARN", &format!("OpenSync pull offline/failed: {reason}"));
                warnings.push(format!("OpenSync remote pull skipped (offline): {reason}"));
            }
            PullOutcome::RebaseRecovered { backup_branch } => {
                let msg = format!(
                    "OpenSync rebase conflict recovered automatically; local commits on {backup_branch}"
                );
                append_log(&effective, "WARN", &msg);
                warnings.push(msg);
            }
        }

        let mut report = import_opencode_vault(&effective, config, os, &mut state, clock)?;
        if let Err(e) = import_opencode_db(&effective, config, os) {
            append_log(&effective, "WARN", &format!("OpenCode SQLite import warning: {e}"));
            warnings.push(format!("OpenCode DB merge skipped: {e}"));
        }
        report.warnings.extend(warnings);

        if state.pending_remote_push && !offline && config.git.auto_push {
            match git.push(branch, token)? {
                PushOutcome::Pushed | PushOutcome::NoRemote => {
                    state.pending_remote_push = false;
                }
                PushOutcome::OfflineOrFailed(_) => {}
            }
        }

        state.last_sync_at = Some(clock.now());
        state.last_error = None;
        state.conflicts.extend(report.conflicts.iter().cloned());
        state.health = if !report.conflicts.is_empty() {
            TrayHealth::ConflictOrError
        } else if offline || state.pending_remote_push {
            TrayHealth::OfflineQueued
        } else {
            TrayHealth::Synced
        };
        report.pending_remote_push = state.pending_remote_push;
        save_state(&effective, &state)?;

        Ok(report)
    }

    pub fn push(
        paths: &AppPaths,
        config: &SyncConfig,
        os: OsKind,
        token: Option<&str>,
        lock_timeout: Duration,
        clock: &dyn Clock,
        reason: &str,
    ) -> Result<SyncReport> {
        let effective = paths
            .for_session(AppSessionKind::OpenCode)
            .with_config_overrides(config);
        if config.paused || !config.opencode.enabled {
            return Ok(SyncReport::default());
        }

        let branch = config.branch_for(AppSessionKind::OpenCode);
        let _lock = SyncLock::acquire_with_timeout(&effective, lock_timeout)?;
        let mut state = load_state(&effective)?;
        state.health = TrayHealth::Syncing;
        let _ = save_state(&effective, &state);

        let git = GitEngine::new(&effective.vault_dir);
        git.ensure_initialized(branch, config.git.remote_url.as_deref())?;

        let mut report = export_opencode_vault(&effective, config, os, &mut state, clock)?;
        if let Err(e) = export_opencode_db(&effective, config, os) {
            append_log(&effective, "WARN", &format!("OpenCode SQLite export warning: {e}"));
            report.warnings.push(format!("OpenCode DB export warning: {e}"));
        }

        let host = hostname_fallback();
        let commit_msg = format!(
            "opensync({}): {} [{}]",
            os.as_str(),
            reason,
            clock.now().format("%Y-%m-%dT%H:%M:%SZ")
        );
        let committed = git.commit_all(&commit_msg)?;
        let mut offline = false;

        if config.git.auto_push && (committed || state.pending_remote_push) {
            match git.push(branch, token)? {
                PushOutcome::Pushed | PushOutcome::NoRemote => {
                    state.pending_remote_push = false;
                }
                PushOutcome::OfflineOrFailed(err) => {
                    offline = true;
                    state.pending_remote_push = true;
                    append_log(&effective, "WARN", &format!("OpenSync push queued offline: {err}"));
                    report
                        .warnings
                        .push(format!("OpenSync committed locally but remote push queued (offline): {err}"));
                }
            }
        }

        if report.conflicts.is_empty() && !offline && committed {
            // Best-effort quick check; commit_all already committed clean changes.
            let _ = host;
        }

        state.last_sync_at = Some(clock.now());
        state.last_error = None;
        state.conflicts.extend(report.conflicts.iter().cloned());
        state.health = if !report.conflicts.is_empty() {
            TrayHealth::ConflictOrError
        } else if offline || state.pending_remote_push {
            TrayHealth::OfflineQueued
        } else {
            TrayHealth::Synced
        };
        report.pending_remote_push = state.pending_remote_push;
        save_state(&effective, &state)?;

        Ok(report)
    }

    pub fn sync_now(
        paths: &AppPaths,
        config: &SyncConfig,
        os: OsKind,
        token: Option<&str>,
        lock_timeout: Duration,
        clock: &dyn Clock,
        reason: &str,
    ) -> Result<SyncReport> {
        let pull_rep = Self::pull(paths, config, os, token, lock_timeout, clock)?;
        let mut push_rep = Self::push(paths, config, os, token, lock_timeout, clock, reason)?;
        push_rep.copied += pull_rep.copied;
        push_rep.updated += pull_rep.updated;
        push_rep.deleted += pull_rep.deleted;
        push_rep.skipped += pull_rep.skipped;
        push_rep.conflicts.extend(pull_rep.conflicts);
        push_rep.warnings.extend(pull_rep.warnings);
        Ok(push_rep)
    }
}

fn export_opencode_vault(
    effective: &AppPaths,
    config: &SyncConfig,
    os: OsKind,
    state: &mut SyncState,
    clock: &dyn Clock,
) -> Result<SyncReport> {
    ensure_vault_scaffold(&effective.vault_dir)?;
    let mapped_ws = crate::vault_sync::effective_workspaces_for_mapping(config);
    let mapper = PathMapper::new(os, &effective.home_dir, &mapped_ws);
    let sanitizer = Sanitizer::from_config(&config.sanitizer)?;
    let mut report = SyncReport::default();

    let live_files = scan_live_opencode_files(effective, config, &mapper, &sanitizer, &mut report)?;
    let vault_files = scan_vault_managed_files(&effective.vault_dir)?;

    let all_keys: BTreeSet<String> = live_files.keys().chain(vault_files.keys()).cloned().collect();
    for rel in all_keys {
        let live = live_files.get(&rel);
        let vault = vault_files.get(&rel);
        let base_hash = state.manifest.get(&rel).map(|m| m.sha256.as_str());

        match (live, vault) {
            (Some(l), None) => {
                let should_export = match base_hash {
                    None => true,
                    Some(base) => l.sha256 != base,
                };
                if should_export {
                    let dest = effective.vault_dir.join(rel.replace('/', std::path::MAIN_SEPARATOR_STR));
                    atomic_write_bytes(&dest, &l.canonical_bytes)?;
                    if l.was_redacted {
                        report.redacted_files += 1;
                    }
                    report.copied += 1;
                    state
                        .manifest
                        .insert(rel.clone(), manifest_entry_from_bytes(&l.canonical_bytes, l.mtime));
                }
            }
            (None, Some(v_path)) => {
                if let Some(base) = base_hash {
                    let v_bytes = fs::read(v_path).map_err(|e| AgySyncError::io_path(v_path, e))?;
                    if sha256_bytes(&v_bytes) == base {
                        fs::remove_file(v_path).map_err(|e| AgySyncError::io_path(v_path, e))?;
                        state.manifest.remove(&rel);
                        report.deleted += 1;
                    }
                }
            }
            (Some(l), Some(v_path)) => {
                let v_bytes = fs::read(v_path).map_err(|e| AgySyncError::io_path(v_path, e))?;
                let v_hash = sha256_bytes(&v_bytes);
                if l.sha256 == v_hash {
                    state
                        .manifest
                        .insert(rel.clone(), manifest_entry_from_bytes(&l.canonical_bytes, l.mtime));
                    continue;
                }
                match base_hash {
                    Some(base) if v_hash == base => {
                        atomic_write_bytes(v_path, &l.canonical_bytes)?;
                        if l.was_redacted {
                            report.redacted_files += 1;
                        }
                        report.updated += 1;
                        state
                            .manifest
                            .insert(rel.clone(), manifest_entry_from_bytes(&l.canonical_bytes, l.mtime));
                    }
                    Some(base) if l.sha256 == base => {}
                    _ => {
                        let conflict = conflict_preserve_both(&rel, &l.live_path, v_path, os, clock)?;
                        atomic_write_bytes(v_path, &l.canonical_bytes)?;
                        state
                            .manifest
                            .insert(rel.clone(), manifest_entry_from_bytes(&l.canonical_bytes, l.mtime));
                        report.conflicts.push(conflict);
                    }
                }
            }
            (None, None) => {}
        }
    }

    report.completed_at = Some(clock.now());
    Ok(report)
}

fn import_opencode_vault(
    effective: &AppPaths,
    config: &SyncConfig,
    os: OsKind,
    state: &mut SyncState,
    clock: &dyn Clock,
) -> Result<SyncReport> {
    ensure_vault_scaffold(&effective.vault_dir)?;
    let mapped_ws = crate::vault_sync::effective_workspaces_for_mapping(config);
    let mapper = PathMapper::new(os, &effective.home_dir, &mapped_ws);
    let sanitizer = Sanitizer::from_config(&config.sanitizer)?;
    let mut report = SyncReport::default();

    let live_files = scan_live_opencode_files(effective, config, &mapper, &sanitizer, &mut report)?;
    let vault_files = scan_vault_managed_files(&effective.vault_dir)?;

    let all_keys: BTreeSet<String> = live_files.keys().chain(vault_files.keys()).cloned().collect();
    for rel in all_keys {
        let Some(target_live) = rel_to_live_path(&rel, effective) else {
            continue;
        };
        let live = live_files.get(&rel);
        let vault = vault_files.get(&rel);
        let base_hash = state.manifest.get(&rel).map(|m| m.sha256.as_str());

        match (vault, live) {
            (Some(v_path), None) => {
                let deleted_locally = base_hash.is_some();
                if !deleted_locally {
                    let v_bytes = fs::read(v_path).map_err(|e| AgySyncError::io_path(v_path, e))?;
                    let local_bytes = denormalize_bytes(&target_live, &v_bytes, &mapper)?;
                    atomic_write_bytes(&target_live, &local_bytes)?;
                    report.copied += 1;
                    state.manifest.insert(
                        rel.clone(),
                        manifest_entry_from_bytes(&v_bytes, file_mtime_unix_secs(&target_live)),
                    );
                }
            }
            (None, Some(l)) => {
                if let Some(base) = base_hash {
                    if l.sha256 == base && l.live_path.exists() {
                        fs::remove_file(&l.live_path)
                            .map_err(|e| AgySyncError::io_path(&l.live_path, e))?;
                        state.manifest.remove(&rel);
                        report.deleted += 1;
                    }
                }
            }
            (Some(v_path), Some(l)) => {
                let v_bytes = fs::read(v_path).map_err(|e| AgySyncError::io_path(v_path, e))?;
                let v_hash = sha256_bytes(&v_bytes);
                if v_hash == l.sha256 {
                    state
                        .manifest
                        .insert(rel.clone(), manifest_entry_from_bytes(&v_bytes, l.mtime));
                    continue;
                }
                match base_hash {
                    Some(base) if l.sha256 == base => {
                        let local_bytes = denormalize_bytes(&target_live, &v_bytes, &mapper)?;
                        atomic_write_bytes(&target_live, &local_bytes)?;
                        report.updated += 1;
                        state.manifest.insert(
                            rel.clone(),
                            manifest_entry_from_bytes(&v_bytes, file_mtime_unix_secs(&target_live)),
                        );
                    }
                    Some(base) if v_hash == base => {}
                    _ => {
                        let conflict = conflict_preserve_both(&rel, &l.live_path, v_path, os, clock)?;
                        report.conflicts.push(conflict);
                    }
                }
            }
            (None, None) => {}
        }
    }

    report.completed_at = Some(clock.now());
    Ok(report)
}

struct LiveRecord {
    live_path: PathBuf,
    canonical_bytes: Vec<u8>,
    sha256: String,
    mtime: i64,
    was_redacted: bool,
}

fn scan_live_opencode_files(
    effective: &AppPaths,
    config: &SyncConfig,
    mapper: &PathMapper,
    sanitizer: &Sanitizer,
    _report: &mut SyncReport,
) -> Result<BTreeMap<String, LiveRecord>> {
    let mut map = BTreeMap::new();

    if config.opencode.sync_config && effective.opencode_config_dir.is_dir() {
        walk_live_root(
            &effective.opencode_config_dir,
            "config",
            true,
            mapper,
            sanitizer,
            &mut map,
        )?;
    }

    let session_diff_dir = effective.opencode_data_dir.join("storage").join("session_diff");
    if config.opencode.sync_sessions_db && session_diff_dir.is_dir() {
        walk_live_root(
            &session_diff_dir,
            "storage/session_diff",
            false,
            mapper,
            sanitizer,
            &mut map,
        )?;
    }

    Ok(map)
}

fn walk_live_root(
    root: &Path,
    vault_prefix: &str,
    is_config_root: bool,
    mapper: &PathMapper,
    sanitizer: &Sanitizer,
    out: &mut BTreeMap<String, LiveRecord>,
) -> Result<()> {
    for entry in WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| {
            let name = e.file_name().to_string_lossy().to_ascii_lowercase();
            if e.file_type().is_dir() {
                !EXCLUDED_CONFIG_DIRS.contains(&name.as_str())
            } else {
                true
            }
        })
    {
        let entry = entry.map_err(|e| AgySyncError::Config(format!("WalkDir error: {e}")))?;
        if !entry.file_type().is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if is_sensitive_filename(&name) {
            continue;
        }
        if is_config_root
            && (name.ends_with(".sqlite")
                || name.ends_with(".sqlite-wal")
                || name.ends_with(".sqlite-shm")
                || name.ends_with(".sqlite-journal")
                || name.ends_with(".db")
                || name.ends_with(".db-wal")
                || name.ends_with(".db-shm")
                || name.ends_with(".db-journal"))
        {
            continue;
        }
        if name.contains(".conflict-") && name.ends_with(".bak") {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        if meta.len() > MAX_STORAGE_FILE_BYTES {
            continue;
        }
        let rel_sub = entry
            .path()
            .strip_prefix(root)
            .map_err(|e| AgySyncError::Config(format!("Path strip failed: {e}")))?;
        let rel_key = format!(
            "{vault_prefix}/{}",
            rel_sub.to_string_lossy().replace('\\', "/")
        );

        let raw = fs::read(entry.path()).map_err(|e| AgySyncError::io_path(entry.path(), e))?;
        let (canonical_bytes, was_redacted) = canonicalize_bytes(entry.path(), &raw, mapper, sanitizer);
        let sha256 = sha256_bytes(&canonical_bytes);
        out.insert(
            rel_key,
            LiveRecord {
                live_path: entry.path().to_path_buf(),
                canonical_bytes,
                sha256,
                mtime: file_mtime_unix_secs(entry.path()),
                was_redacted,
            },
        );
    }
    Ok(())
}

fn scan_vault_managed_files(vault_dir: &Path) -> Result<BTreeMap<String, PathBuf>> {
    let mut map = BTreeMap::new();
    for subdir in ["config", "storage"] {
        let base = vault_dir.join(subdir);
        if !base.is_dir() {
            continue;
        }
        for entry in WalkDir::new(&base).follow_links(false).into_iter().flatten() {
            if entry.file_type().is_file() {
                if let Ok(rel) = entry.path().strip_prefix(vault_dir) {
                    map.insert(
                        rel.to_string_lossy().replace('\\', "/"),
                        entry.path().to_path_buf(),
                    );
                }
            }
        }
    }
    Ok(map)
}

fn rel_to_live_path(rel: &str, effective: &AppPaths) -> Option<PathBuf> {
    let (base, sub) = if let Some(rest) = rel.strip_prefix("config/") {
        (effective.opencode_config_dir.clone(), rest)
    } else {
        let rest = rel.strip_prefix("storage/session_diff/")?;
        (
            effective
                .opencode_data_dir
                .join("storage")
                .join("session_diff"),
            rest,
        )
    };

    let safe_sub = crate::config::validate_safe_relative_path(sub).ok()?;
    let file_name = safe_sub.file_name()?.to_string_lossy().to_ascii_lowercase();
    if is_sensitive_filename(&file_name) {
        return None;
    }
    Some(base.join(safe_sub))
}

fn canonicalize_bytes(
    file_path: &Path,
    raw: &[u8],
    mapper: &PathMapper,
    sanitizer: &Sanitizer,
) -> (Vec<u8>, bool) {
    let Ok(text) = std::str::from_utf8(raw) else {
        return (raw.to_vec(), false);
    };
    let mapped = mapper
        .normalize_file(file_path, text)
        .unwrap_or_else(|_| text.to_string());
    let sanitized = sanitizer.sanitize_str(&mapped);
    (
        sanitized.content.into_bytes(),
        !sanitized.redactions.is_empty(),
    )
}

fn denormalize_bytes(target_path: &Path, vault_bytes: &[u8], mapper: &PathMapper) -> Result<Vec<u8>> {
    let Ok(text) = std::str::from_utf8(vault_bytes) else {
        return Ok(vault_bytes.to_vec());
    };
    let out = mapper
        .denormalize_file(target_path, text)
        .unwrap_or_else(|_| text.to_string());
    Ok(out.into_bytes())
}

fn is_sensitive_filename(lower_name: &str) -> bool {
    EXCLUDED_SENSITIVE_FILES.contains(&lower_name)
        || lower_name.starts_with(".env.")
        || lower_name.starts_with("id_rsa")
        || lower_name.starts_with("id_ed25519")
        || lower_name == ".npmrc"
        || lower_name == ".netrc"
        || lower_name.ends_with(".pem")
        || lower_name.ends_with(".key")
        || lower_name.ends_with(".p12")
        || lower_name.ends_with(".pfx")
        || lower_name.ends_with(".kdbx")
}

fn ensure_vault_scaffold(vault_dir: &Path) -> Result<()> {
    fs::create_dir_all(vault_dir).map_err(|e| AgySyncError::io_path(vault_dir, e))?;
    let gi = vault_dir.join(".gitignore");
    if !gi.exists() {
        atomic_write_str(&gi, &vault_gitignore_content())?;
    }
    Ok(())
}

fn conflict_preserve_both(
    rel_path: &str,
    live_path: &Path,
    vault_path: &Path,
    os: OsKind,
    clock: &dyn Clock,
) -> Result<ConflictRecord> {
    let host = hostname_fallback();
    let ts = clock.now().format("%Y%m%dT%H%M%SZ");
    let conflict_name = format!(
        "{}.conflict-{}-{}.bak",
        live_path.display(),
        host,
        ts
    );
    let conflict_path = PathBuf::from(conflict_name);
    let vault_bytes = fs::read(vault_path).map_err(|e| AgySyncError::io_path(vault_path, e))?;
    atomic_write_bytes(&conflict_path, &vault_bytes)?;
    Ok(ConflictRecord {
        relative_path: rel_path.to_string(),
        conflict_copy_path: conflict_path.to_string_lossy().into_owned(),
        detected_at: clock.now(),
        source_os: os.as_str().to_string(),
        resolved: false,
    })
}

fn hostname_fallback() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "unknown-host".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{OsKind, SyncConfig};
    use crate::vault_sync::SystemClock;
    use std::process::Command;
    use tempfile::TempDir;

    #[test]
    fn opencode_sync_isolates_opensync_branch_from_main() {
        let tmp = TempDir::new().unwrap();
        let remote_bare = tmp.path().join("remote.git");
        let st = Command::new("git")
            .args(["init", "--bare"])
            .arg(&remote_bare)
            .status()
            .unwrap();
        assert!(st.success());

        let paths = AppPaths::from_roots(
            tmp.path().join("home"),
            tmp.path().join("gemini"),
            tmp.path().join("agysync"),
        );
        fs::create_dir_all(&paths.opencode_config_dir).unwrap();
        fs::write(
            paths.opencode_config_dir.join("opencode.json"),
            r#"{"model": "anthropic/claude-sonnet"}"#,
        )
        .unwrap();
        // Credentials must never be exported.
        fs::write(paths.opencode_config_dir.join("auth.json"), r#"{"token":"secret"}"#).unwrap();

        let mut config = SyncConfig::default();
        config.git.remote_url = Some(remote_bare.to_string_lossy().into_owned());
        config.git.auto_push = true;

        let report = OpenCodeSyncOrchestrator::sync_now(
            &paths,
            &config,
            OsKind::Windows,
            None,
            Duration::from_secs(5),
            &SystemClock,
            "test-opensync",
        )
        .unwrap();

        assert!(report.copied >= 1);
        assert!(paths.opencode_vault_dir.join("config/opencode.json").is_file());
        assert!(!paths.opencode_vault_dir.join("config/auth.json").exists());
        // Antigravity main vault remains untouched.
        assert!(!paths.vault_dir.join("config/opencode.json").exists());

        // Remote branch `OpenSync` exists; `main` was not polluted by OpenCode config.
        let branches = Command::new("git")
            .current_dir(&remote_bare)
            .args(["branch", "--list"])
            .output()
            .unwrap();
        let branch_txt = String::from_utf8_lossy(&branches.stdout);
        assert!(branch_txt.contains("OpenSync"), "branches: {branch_txt}");
    }
}
