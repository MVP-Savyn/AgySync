use crate::bundler::archiver::{decompress_chunks_to_dir, sanitize_filename_slug};
use crate::config::{atomic_write_str, sanitize_slug, save_config, AppPaths};
use crate::error::{AgySyncError, Result};
use crate::manifest::file_mtime_unix_secs;
use crate::models::{BundleRecord, OsKind, SyncConfig, WorkspaceMapping};
use crate::path_mapper::PathMapper;
use crate::projects::discovery::DEFAULT_EXCLUDED_PROJECT_DIRS;
use crate::vault_sync::effective_workspaces_for_mapping;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use tempfile::{NamedTempFile, TempDir};
use walkdir::WalkDir;

/// Local file detected as newer than the remote bundle's `created_at` timestamp.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewerLocalFile {
    pub relative_path: String,
    pub local_mtime_unix_secs: i64,
    pub bundle_created_unix_secs: i64,
}

#[derive(Debug, Clone, Default)]
pub struct ExtractOptions {
    /// Proceed even if local files are newer than `bundle.created_at`.
    pub force_overwrite: bool,
    /// Create a quick backup copy of overwritten source files under `~/.agysync/backups/` first.
    pub create_backup: bool,
    /// Target OS used for rewriting Antigravity memory paths via `PathMapper`.
    pub target_os: Option<OsKind>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ExtractOutcome {
    /// Extraction paused because destination contains files newer than `bundle.created_at`.
    NeedsConfirmation {
        dest_dir: PathBuf,
        newer_files: Vec<NewerLocalFile>,
    },
    /// Extraction succeeded, preserving destination OS dependencies and linking paths in Antigravity.
    Extracted {
        dest_dir: PathBuf,
        files_applied: usize,
        preserved_dep_dirs: Vec<String>,
        backup_dir: Option<PathBuf>,
        rewritten_memory_files: usize,
        linked_workspace_alias: String,
    },
}

/// Inspect `dest_dir` for any local source files modified more recently than `bundle_created_at`,
/// ignoring `.git/` and destination OS dependency directories (`node_modules/`, `target/`, `.venv/`).
pub fn find_newer_local_files(
    dest_dir: &Path,
    bundle_created_at: DateTime<Utc>,
) -> Vec<NewerLocalFile> {
    if !dest_dir.is_dir() {
        return Vec::new();
    }
    let bundle_ts = bundle_created_at.timestamp();
    let mut newer = Vec::new();

    for entry in WalkDir::new(dest_dir)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| {
            if e.depth() == 0 {
                return true;
            }
            if e.file_type().is_dir() {
                let name = e.file_name().to_string_lossy();
                if name == ".git"
                    || DEFAULT_EXCLUDED_PROJECT_DIRS
                        .iter()
                        .any(|d| d.eq_ignore_ascii_case(&name))
                {
                    return false;
                }
            }
            true
        })
    {
        let Ok(entry) = entry else { continue };
        if !entry.file_type().is_file() {
            continue;
        }
        let mtime = file_mtime_unix_secs(entry.path());
        if mtime > bundle_ts {
            if let Ok(rel) = entry.path().strip_prefix(dest_dir) {
                newer.push(NewerLocalFile {
                    relative_path: rel.to_string_lossy().replace('\\', "/"),
                    local_mtime_unix_secs: mtime,
                    bundle_created_unix_secs: bundle_ts,
                });
            }
        }
    }

    newer.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));
    newer
}

/// Safely extract verified `.tar.zst` chunk files into `dest_dir` via a staging directory,
/// preserving destination OS dependencies (`node_modules/`, `target/`, `.venv/`, etc.),
/// linking `project_id <-> dest_dir` in `config.toml`, and rewriting Antigravity memory paths
/// (`brain/` and `knowledge/`) via `PathMapper`.
pub fn extract_and_link_project(
    paths: &AppPaths,
    config: &mut SyncConfig,
    bundle: &BundleRecord,
    chunk_parts: Vec<(PathBuf, Option<String>)>,
    dest_dir: &Path,
    opts: &ExtractOptions,
) -> Result<ExtractOutcome> {
    let effective = paths.with_config_overrides(config);

    // 1. Check for newer local files unless explicitly confirmed.
    if !opts.force_overwrite && dest_dir.is_dir() {
        let newer_files = find_newer_local_files(dest_dir, bundle.created_at);
        if !newer_files.is_empty() {
            return Ok(ExtractOutcome::NeedsConfirmation {
                dest_dir: dest_dir.to_path_buf(),
                newer_files,
            });
        }
    }

    // 2. Decompress & verify full SHA-256 in an isolated staging directory first.
    fs::create_dir_all(effective.staging_dir())
        .map_err(|e| AgySyncError::io_path(effective.staging_dir(), e))?;
    let staging_tmp = TempDir::new_in(effective.staging_dir())?;
    let staging_root = staging_tmp.path().join("unpacked");
    decompress_chunks_to_dir(
        chunk_parts,
        Some(bundle.archive_sha256.clone()),
        &staging_root,
    )?;

    // 3. Optional quick backup of existing files in dest_dir that will be overwritten.
    let backup_dir = if opts.create_backup && dest_dir.is_dir() {
        let ts = Utc::now().format("%Y%m%dT%H%M%SZ");
        let safe_id = sanitize_slug(&bundle.project_id);
        let bdir = effective
            .agysync_dir
            .join("backups")
            .join(format!("{safe_id}-{ts}"));
        create_quick_backup_for_overlay(&staging_root, dest_dir, &bdir)?;
        Some(bdir)
    } else {
        None
    };

    // 4. Record existing destination OS dependency folders so we guarantee they stay intact.
    fs::create_dir_all(dest_dir).map_err(|e| AgySyncError::io_path(dest_dir, e))?;
    let preserved_dep_dirs = detect_existing_dep_dirs(dest_dir);

    // 5. Overlay staging files onto dest_dir atomically (never deleting OS dep folders).
    let files_applied = overlay_staging_preserving_deps(&staging_root, dest_dir)?;

    // 6. Persist `project_id <-> local_path` mapping in config.toml and rewrite Antigravity memory.
    let target_os = opts.target_os.unwrap_or_else(OsKind::current);
    let alias = upsert_project_workspace_mapping(config, &bundle.project_id, &bundle.project_name, dest_dir);
    let synced_at = Utc::now().timestamp() + 1;
    if let Some(ws) = config
        .workspaces
        .iter_mut()
        .find(|w| w.project_id.as_deref() == Some(bundle.project_id.as_str()))
    {
        ws.last_synced_sha256 = Some(bundle.archive_sha256.clone());
        ws.last_synced_at_unix_secs = Some(synced_at);
    }
    save_config(paths, config)?;

    let rewritten_memory_files = rewrite_antigravity_memory_paths(&effective, config, target_os)?;

    Ok(ExtractOutcome::Extracted {
        dest_dir: dest_dir.to_path_buf(),
        files_applied,
        preserved_dep_dirs,
        backup_dir,
        rewritten_memory_files,
        linked_workspace_alias: alias,
    })
}

fn detect_existing_dep_dirs(dest_dir: &Path) -> Vec<String> {
    let mut preserved = Vec::new();
    for dep in DEFAULT_EXCLUDED_PROJECT_DIRS {
        if dest_dir.join(dep).is_dir() {
            preserved.push((*dep).to_string());
        }
    }
    preserved
}

fn stream_copy_atomic(src: &Path, target: &Path) -> Result<()> {
    let parent = target.parent().ok_or_else(|| {
        AgySyncError::Config(format!("Target path has no parent: {}", target.display()))
    })?;
    fs::create_dir_all(parent).map_err(|e| AgySyncError::io_path(parent, e))?;

    let mut in_file = File::open(src).map_err(|e| AgySyncError::io_path(src, e))?;
    let meta = in_file.metadata().map_err(|e| AgySyncError::io_path(src, e))?;
    let mut tmp = NamedTempFile::new_in(parent).map_err(|e| AgySyncError::io_path(parent, e))?;
    io::copy(&mut in_file, tmp.as_file_mut()).map_err(|e| AgySyncError::io_path(target, e))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = fs::Permissions::from_mode(meta.permissions().mode());
        let _ = tmp.as_file().set_permissions(perms);
    }
    #[cfg(not(unix))]
    let _ = meta;

    let mut attempt = 0u32;
    loop {
        match tmp.persist(target) {
            Ok(_) => return Ok(()),
            Err(persist_err) => {
                let raw = persist_err.error.raw_os_error();
                let retryable = persist_err.error.kind() == io::ErrorKind::PermissionDenied
                    || raw == Some(5)
                    || raw == Some(32);
                if retryable && attempt < 8 {
                    attempt += 1;
                    tmp = persist_err.file;
                    std::thread::sleep(std::time::Duration::from_millis(20 * u64::from(attempt)));
                    continue;
                }
                return Err(AgySyncError::io_path(target, persist_err.error));
            }
        }
    }
}

fn create_quick_backup_for_overlay(
    staging_root: &Path,
    dest_dir: &Path,
    backup_dir: &Path,
) -> Result<()> {
    for entry in WalkDir::new(staging_root)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| {
            if e.depth() == 0 {
                return true;
            }
            if e.file_type().is_dir() {
                let name = e.file_name().to_string_lossy();
                if DEFAULT_EXCLUDED_PROJECT_DIRS
                    .iter()
                    .any(|d| d.eq_ignore_ascii_case(&name))
                {
                    return false;
                }
            }
            true
        })
    {
        let Ok(entry) = entry else { continue };
        if !entry.file_type().is_file() {
            continue;
        }
        let Ok(rel) = entry.path().strip_prefix(staging_root) else {
            continue;
        };
        let existing = dest_dir.join(rel);
        if existing.is_file() {
            stream_copy_atomic(&existing, &backup_dir.join(rel))?;
        }
    }
    Ok(())
}

fn overlay_staging_preserving_deps(staging_root: &Path, dest_dir: &Path) -> Result<usize> {
    let mut applied = 0usize;
    for entry in WalkDir::new(staging_root)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| {
            if e.depth() == 0 {
                return true;
            }
            if e.file_type().is_dir() {
                let name = e.file_name().to_string_lossy();
                if DEFAULT_EXCLUDED_PROJECT_DIRS
                    .iter()
                    .any(|d| d.eq_ignore_ascii_case(&name))
                {
                    return false;
                }
            }
            true
        })
    {
        let entry = entry.map_err(|e| AgySyncError::Transfer(format!("Staging walk error: {e}")))?;
        if entry.depth() == 0 {
            continue;
        }
        let rel = entry
            .path()
            .strip_prefix(staging_root)
            .map_err(|e| AgySyncError::Transfer(format!("Staging strip_prefix error: {e}")))?;
        let target = dest_dir.join(rel);

        if entry.file_type().is_dir() {
            fs::create_dir_all(&target).map_err(|e| AgySyncError::io_path(&target, e))?;
        } else if entry.file_type().is_file() {
            stream_copy_atomic(entry.path(), &target)?;
            applied += 1;
        }
    }
    Ok(applied)
}

/// Bind `project_id <-> local_path` inside `config.workspaces`, returning the workspace alias.
pub fn upsert_project_workspace_mapping(
    config: &mut SyncConfig,
    project_id: &str,
    project_name: &str,
    dest_dir: &Path,
) -> String {
    if let Some(existing) = config
        .workspaces
        .iter_mut()
        .find(|w| w.project_id.as_deref() == Some(project_id))
    {
        existing.local_path = dest_dir.to_path_buf();
        return existing.alias.clone();
    }

    let base_alias = sanitize_filename_slug(project_name);
    if let Some(existing_by_alias) = config
        .workspaces
        .iter_mut()
        .find(|w| w.alias.eq_ignore_ascii_case(&base_alias) && w.project_id.is_none())
    {
        existing_by_alias.project_id = Some(project_id.to_string());
        existing_by_alias.local_path = dest_dir.to_path_buf();
        return existing_by_alias.alias.clone();
    }

    let alias = if config.workspaces.iter().any(|w| w.alias == base_alias) {
        let suffix: String = project_id
            .chars()
            .rev()
            .take(4)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        let candidate = format!("{base_alias}-{suffix}");
        if config.workspaces.iter().any(|w| w.alias == candidate) {
            format!("{base_alias}-{}", sanitize_slug(project_id))
        } else {
            candidate
        }
    } else {
        base_alias
    };

    config.workspaces.push(WorkspaceMapping {
        alias: alias.clone(),
        local_path: dest_dir.to_path_buf(),
        project_id: Some(project_id.to_string()),
        last_synced_sha256: None,
        last_synced_at_unix_secs: None,
    });
    alias
}

/// Rewrite canonical `{{AGY_PROJ:<id>}}` and `{{AGY_WS:<alias>}}` tokens across Antigravity's
/// `brain/` root artifacts and `knowledge/` files atomically using `PathMapper`.
pub fn rewrite_antigravity_memory_paths(
    effective: &AppPaths,
    config: &SyncConfig,
    target_os: OsKind,
) -> Result<usize> {
    let mapped_workspaces = effective_workspaces_for_mapping(config);
    let mapper = PathMapper::new(target_os, &effective.home_dir, &mapped_workspaces);
    let mut rewritten = 0usize;

    let targets: &[(PathBuf, Option<usize>)] = &[
        (effective.antigravity_dir.join("knowledge"), None),
        (effective.antigravity_dir.join("brain"), Some(2)),
    ];

    for (root, max_depth) in targets {
        if !root.is_dir() {
            continue;
        }
        let mut walker = WalkDir::new(root).follow_links(false);
        if let Some(d) = max_depth {
            walker = walker.max_depth(*d);
        }

        for entry in walker.into_iter().filter_entry(|e| {
            if e.depth() == 0 {
                return true;
            }
            if e.file_type().is_dir() {
                let name = e.file_name().to_string_lossy();
                return !matches!(
                    name.as_ref(),
                    ".system_generated" | "scratch" | ".tempmediaStorage" | "browser_sandbox"
                );
            }
            true
        }) {
            let Ok(entry) = entry else { continue };
            if !entry.file_type().is_file() || !PathMapper::is_mappable_file(entry.path()) {
                continue;
            }
            let Ok(original) = fs::read_to_string(entry.path()) else {
                continue;
            };
            if !original.contains("{{AGY_") {
                continue;
            }
            let Ok(updated) = mapper.denormalize_file(entry.path(), &original) else {
                continue;
            };
            if updated != original {
                atomic_write_str(entry.path(), &updated)?;
                rewritten += 1;
            }
        }
    }

    Ok(rewritten)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bundler::{archive_project_streaming, ArchiveOptions};
    use crate::config::load_config;
    use crate::models::{BundlePart, BundleProviderKind};
    use chrono::TimeZone;
    use tempfile::TempDir;

    #[test]
    fn restores_on_new_os_preserves_local_deps_confirms_newer_and_rewrites_memory() {
        let tmp = TempDir::new().unwrap();

        // 1. Source project on Windows
        let win_proj = tmp.path().join("win_src");
        atomic_write_str(&win_proj.join("src/app.ts"), "export const v = 2;\n").unwrap();
        atomic_write_str(&win_proj.join(".env"), "PORT=8080\n").unwrap();

        let chunks_dir = tmp.path().join("chunks");
        let archive = archive_project_streaming(
            &win_proj,
            &chunks_dir,
            "my-webapp",
            &ArchiveOptions::default(),
            |_| {},
        )
        .unwrap();

        let bundle = BundleRecord {
            project_id: "proj_998877665544".to_string(),
            project_name: "my-webapp".to_string(),
            git_remote: None,
            source_os: "windows".to_string(),
            machine_name: "WIN11".to_string(),
            machine_id: Some("mach_testwin11000001".to_string()),
            created_at: Utc.with_ymd_and_hms(2025, 1, 1, 0, 0, 0).unwrap(),
            provider: BundleProviderKind::GithubRelease,
            is_public_link: false,
            total_size_bytes: archive.total_size_bytes,
            archive_sha256: archive.archive_sha256.clone(),
            github: None,
            gofile: None,
            parts: archive
                .parts
                .iter()
                .map(|p| BundlePart {
                    index: p.index,
                    filename: p.filename.clone(),
                    asset_id: None,
                    download_url: None,
                    size: p.size,
                    sha256: p.sha256.clone(),
                })
                .collect(),
        };

        // 2. Linux destination with no prior mapping, pre-existing Linux node_modules, and memory files
        let lin_paths = AppPaths::from_roots(
            tmp.path().join("linux_home"),
            tmp.path().join("linux_home/.gemini"),
            tmp.path().join("linux_home/.agysync"),
        );
        let mut lin_cfg = SyncConfig::default();

        atomic_write_str(
            &lin_paths.antigravity_dir.join("brain/conv-1/plan.md"),
            "Open [app](file:///{{AGY_PROJ:proj_998877665544}}/src/app.ts)\n",
        )
        .unwrap();
        atomic_write_str(
            &lin_paths.antigravity_dir.join("knowledge/notes.md"),
            "Root: {{AGY_WS:my-webapp}}/src/app.ts\n",
        )
        .unwrap();

        let lin_dest = tmp.path().join("linux_home/code/my-webapp");
        atomic_write_str(
            &lin_dest.join("node_modules/esbuild/linux-native.bin"),
            "LINUX_ELF_BINARY",
        )
        .unwrap();
        // Newer local file than bundle's 2025 timestamp -> MUST trigger NeedsConfirmation!
        atomic_write_str(&lin_dest.join("src/app.ts"), "export const v = 999;\n").unwrap();

        let parts_vec: Vec<(PathBuf, Option<String>)> = archive
            .parts
            .iter()
            .map(|p| (p.path.clone(), Some(p.sha256.clone())))
            .collect();

        let first_attempt = extract_and_link_project(
            &lin_paths,
            &mut lin_cfg,
            &bundle,
            parts_vec.clone(),
            &lin_dest,
            &ExtractOptions {
                force_overwrite: false,
                create_backup: false,
                target_os: Some(OsKind::Linux),
            },
        )
        .unwrap();

        match first_attempt {
            ExtractOutcome::NeedsConfirmation { newer_files, .. } => {
                assert_eq!(newer_files.len(), 1);
                assert_eq!(newer_files[0].relative_path, "src/app.ts");
            }
            other => panic!("expected NeedsConfirmation, got {other:?}"),
        }

        // Now confirm with quick backup enabled!
        let confirmed = extract_and_link_project(
            &lin_paths,
            &mut lin_cfg,
            &bundle,
            parts_vec,
            &lin_dest,
            &ExtractOptions {
                force_overwrite: true,
                create_backup: true,
                target_os: Some(OsKind::Linux),
            },
        )
        .unwrap();

        match confirmed {
            ExtractOutcome::Extracted {
                files_applied,
                preserved_dep_dirs,
                backup_dir,
                rewritten_memory_files,
                linked_workspace_alias,
                ..
            } => {
                assert_eq!(files_applied, 2);
                assert!(preserved_dep_dirs.contains(&"node_modules".to_string()));
                assert_eq!(rewritten_memory_files, 2);
                assert_eq!(linked_workspace_alias, "my-webapp");
                let bdir = backup_dir.expect("quick backup created");
                assert_eq!(
                    fs::read_to_string(bdir.join("src/app.ts")).unwrap(),
                    "export const v = 999;\n"
                );
            }
            other => panic!("expected Extracted, got {other:?}"),
        }

        // Verify Linux-native node_modules was untouched!
        assert_eq!(
            fs::read_to_string(lin_dest.join("node_modules/esbuild/linux-native.bin")).unwrap(),
            "LINUX_ELF_BINARY"
        );
        assert_eq!(
            fs::read_to_string(lin_dest.join("src/app.ts")).unwrap(),
            "export const v = 2;\n"
        );

        // Verify config.toml persisted the project_id <-> local_path mapping!
        let saved_cfg = load_config(&lin_paths).unwrap();
        assert_eq!(saved_cfg.workspaces.len(), 1);
        assert_eq!(
            saved_cfg.workspaces[0].project_id.as_deref(),
            Some("proj_998877665544")
        );

        // Verify brain/ and knowledge/ paths were rewritten to the new Linux path!
        let plan_md =
            fs::read_to_string(lin_paths.antigravity_dir.join("brain/conv-1/plan.md")).unwrap();
        let notes_md =
            fs::read_to_string(lin_paths.antigravity_dir.join("knowledge/notes.md")).unwrap();
        let expected_slash = lin_dest.to_string_lossy().replace('\\', "/");
        assert!(
            plan_md.contains(expected_slash.trim_start_matches('/')),
            "plan_md was: {plan_md}"
        );
        assert!(
            notes_md.contains(&expected_slash),
            "notes_md was: {notes_md}"
        );
    }
}
