use crate::config::{atomic_write_bytes, atomic_write_str, AppPaths};
use crate::error::{AgySyncError, Result};
use crate::exclusions::{vault_gitignore_content, ExclusionDecision, ExclusionEngine};
use crate::manifest::{file_mtime_unix_secs, manifest_entry_from_bytes, sha256_bytes};
use crate::models::{ConflictRecord, OsKind, SyncConfig, SyncReport, SyncState};
use crate::path_mapper::PathMapper;
use crate::sanitizer::Sanitizer;
use chrono::{DateTime, Utc};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

/// Injectable clock trait so conflict/backup timestamps are deterministic in tests.
pub trait Clock: Send + Sync {
    fn now(&self) -> DateTime<Utc>;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> DateTime<Utc> {
        Utc::now()
    }
}

/// Core atomic synchronization engine between live Antigravity directories and the isolated Vault.
/// Never touches live files during export, and writes all updates atomically via temp file + rename.
pub struct VaultSyncEngine {
    paths: AppPaths,
    config: SyncConfig,
    os: OsKind,
    mapper: PathMapper,
    sanitizer: Sanitizer,
    exclusions: ExclusionEngine,
}

#[derive(Debug, Clone)]
struct LiveFileRecord {
    live_path: PathBuf,
    canonical_bytes: Vec<u8>,
    canonical_sha256: String,
    mtime_secs: i64,
    was_redacted: bool,
}

#[derive(Debug, Clone)]
struct VaultFileRecord {
    vault_path: PathBuf,
    raw_bytes: Vec<u8>,
    sha256: String,
    mtime_secs: i64,
}

impl VaultSyncEngine {
    pub fn new(paths: AppPaths, config: SyncConfig, os: OsKind) -> Result<Self> {
        let effective_paths = paths.with_config_overrides(&config);
        let mapped_workspaces = effective_workspaces_for_mapping(&config);
        let mapper = PathMapper::new(os, &effective_paths.home_dir, &mapped_workspaces);
        let sanitizer = Sanitizer::from_config(&config.sanitizer)?;
        let exclusions = ExclusionEngine::from_scope(&config.scope)?;
        Ok(Self {
            paths: effective_paths,
            config,
            os,
            mapper,
            sanitizer,
            exclusions,
        })
    }

    /// Ensure Vault root and `.gitignore` exist.
    pub fn ensure_vault_scaffold(&self) -> Result<()> {
        fs::create_dir_all(&self.paths.vault_dir)
            .map_err(|e| AgySyncError::io_path(&self.paths.vault_dir, e))?;
        let gitignore_path = self.paths.vault_dir.join(".gitignore");
        if !gitignore_path.exists() {
            atomic_write_str(&gitignore_path, &vault_gitignore_content())?;
        }
        Ok(())
    }

    /// Export changes from live Antigravity directories into the Vault (`Live -> Vault`).
    /// Updates `state.manifest` in memory for entries written or deleted in the Vault.
    pub fn export_to_vault(
        &self,
        state: &mut SyncState,
        clock: &dyn Clock,
    ) -> Result<SyncReport> {
        self.ensure_vault_scaffold()?;
        let mut report = SyncReport::default();

        let live_files = self.scan_live_files(&mut report)?;
        let vault_files = self.scan_vault_files(&mut report)?;

        let all_keys: BTreeSet<String> = live_files
            .keys()
            .chain(vault_files.keys())
            .cloned()
            .collect();

        for rel_path in all_keys {
            let live = live_files.get(&rel_path);
            let vault = vault_files.get(&rel_path);
            let base_hash = state.manifest.get(&rel_path).map(|m| m.sha256.as_str());

            match (live, vault) {
                (Some(l), None) => {
                    // Only export if it is a new local file or modified after remote deletion.
                    let should_export = match base_hash {
                        None => true,
                        Some(base) => l.canonical_sha256 != base,
                    };
                    if should_export {
                        let dest = self.vault_abs_path(&rel_path);
                        atomic_write_bytes(&dest, &l.canonical_bytes)?;
                        if l.was_redacted {
                            report.redacted_files += 1;
                        }
                        report.copied += 1;
                        state.manifest.insert(
                            rel_path.clone(),
                            manifest_entry_from_bytes(&l.canonical_bytes, l.mtime_secs),
                        );
                    }
                }
                (None, Some(v)) => {
                    // File exists in Vault but missing locally.
                    // Delete from Vault ONLY if it was previously synced AND untouched in Vault.
                    if let Some(base) = base_hash {
                        if v.sha256 == base {
                            if v.vault_path.exists() {
                                fs::remove_file(&v.vault_path)
                                    .map_err(|e| AgySyncError::io_path(&v.vault_path, e))?;
                            }
                            cleanup_empty_parents(&v.vault_path, &self.paths.vault_dir);
                            state.manifest.remove(&rel_path);
                            report.deleted += 1;
                        }
                    }
                }
                (Some(l), Some(v)) => {
                    if l.canonical_sha256 == v.sha256 {
                        state.manifest.insert(
                            rel_path.clone(),
                            manifest_entry_from_bytes(&l.canonical_bytes, l.mtime_secs),
                        );
                        continue;
                    }

                    match base_hash {
                        // Clean local edit: Vault matches last synced base -> overwrite Vault.
                        Some(base) if v.sha256 == base => {
                            atomic_write_bytes(&v.vault_path, &l.canonical_bytes)?;
                            if l.was_redacted {
                                report.redacted_files += 1;
                            }
                            report.updated += 1;
                            state.manifest.insert(
                                rel_path.clone(),
                                manifest_entry_from_bytes(&l.canonical_bytes, l.mtime_secs),
                            );
                        }
                        // Clean remote edit: Local matches base, Vault is newer -> wait for pull.
                        Some(base) if l.canonical_sha256 == base => {}
                        // True concurrent conflict (both modified or both created independently).
                        _ => {
                            let conflict = self.resolve_conflict(
                                &rel_path,
                                l,
                                v,
                                state,
                                clock,
                                &mut report,
                            )?;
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

    /// Import changes from the Vault into live Antigravity directories (`Vault -> Live`).
    /// Denormalizes canonical paths for the current OS and writes atomically.
    pub fn import_from_vault(
        &self,
        state: &mut SyncState,
        clock: &dyn Clock,
    ) -> Result<SyncReport> {
        self.ensure_vault_scaffold()?;
        let mut report = SyncReport::default();

        let live_files = self.scan_live_files(&mut report)?;
        let vault_files = self.scan_vault_files(&mut report)?;

        let all_keys: BTreeSet<String> = live_files
            .keys()
            .chain(vault_files.keys())
            .cloned()
            .collect();

        for rel_path in all_keys {
            let live = live_files.get(&rel_path);
            let vault = vault_files.get(&rel_path);
            let base_hash = state.manifest.get(&rel_path).map(|m| m.sha256.as_str());

            match (live, vault) {
                (None, Some(v)) => {
                    // Missing locally, present in Vault.
                    match base_hash {
                        // Never synced before -> brand new remote file -> materialize locally.
                        None => {
                            self.write_vault_entry_to_live(&rel_path, &v.raw_bytes)?;
                            report.copied += 1;
                            let canon = canonicalize_text_lf(&v.raw_bytes);
                            state.manifest.insert(
                                rel_path.clone(),
                                manifest_entry_from_bytes(&canon, v.mtime_secs),
                            );
                        }
                        // Previously synced, and untouched in Vault -> intentional local deletion.
                        Some(base) if v.sha256 == base => {}
                        // Deleted locally AND modified remotely -> restore remote to guarantee zero data loss.
                        Some(_) => {
                            self.write_vault_entry_to_live(&rel_path, &v.raw_bytes)?;
                            report.updated += 1;
                            report.warnings.push(format!(
                                "Restored remotely modified file that was deleted locally: {rel_path}"
                            ));
                            let canon = canonicalize_text_lf(&v.raw_bytes);
                            state.manifest.insert(
                                rel_path.clone(),
                                manifest_entry_from_bytes(&canon, v.mtime_secs),
                            );
                        }
                    }
                }
                (Some(l), None) => {
                    // Present locally, missing in Vault.
                    // Delete locally ONLY if it was previously synced AND unchanged locally.
                    if let Some(base) = base_hash {
                        if l.canonical_sha256 == base {
                            if l.live_path.exists() {
                                fs::remove_file(&l.live_path)
                                    .map_err(|e| AgySyncError::io_path(&l.live_path, e))?;
                            }
                            state.manifest.remove(&rel_path);
                            report.deleted += 1;
                        } else {
                            // Local edits vs remote deletion: keep local file (zero data loss).
                            report.warnings.push(format!(
                                "Preserved locally modified file deleted remotely: {rel_path}"
                            ));
                        }
                    }
                }
                (Some(l), Some(v)) => {
                    if l.canonical_sha256 == v.sha256 {
                        let canon = canonicalize_text_lf(&v.raw_bytes);
                        state.manifest.insert(
                            rel_path.clone(),
                            manifest_entry_from_bytes(&canon, v.mtime_secs),
                        );
                        continue;
                    }

                    match base_hash {
                        // Clean remote edit: local matches base -> apply Vault to live.
                        Some(base) if l.canonical_sha256 == base => {
                            self.write_vault_entry_to_live(&rel_path, &v.raw_bytes)?;
                            report.updated += 1;
                            let canon = canonicalize_text_lf(&v.raw_bytes);
                            state.manifest.insert(
                                rel_path.clone(),
                                manifest_entry_from_bytes(&canon, v.mtime_secs),
                            );
                        }
                        // Clean local edit: Vault matches base -> do not clobber local edits.
                        Some(base) if v.sha256 == base => {}
                        // True concurrent conflict.
                        _ => {
                            let conflict = self.resolve_conflict(
                                &rel_path,
                                l,
                                v,
                                state,
                                clock,
                                &mut report,
                            )?;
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

    /// Resolve a true concurrent conflict: keep the newer version at `rel_path`, preserve the
    /// older version at `<stem>.conflict-<os>-<timestamp><ext>` in both live and Vault,
    /// and append a `ConflictRecord` to `state.conflicts`.
    fn resolve_conflict(
        &self,
        rel_path: &str,
        live: &LiveFileRecord,
        vault: &VaultFileRecord,
        state: &mut SyncState,
        clock: &dyn Clock,
        report: &mut SyncReport,
    ) -> Result<ConflictRecord> {
        let now = clock.now();
        let conflict_rel = conflict_copy_rel_path(rel_path, self.os, now);
        let conflict_vault_path = self.vault_abs_path(&conflict_rel);

        let local_wins = live.mtime_secs >= vault.mtime_secs;
        let (winner_canon, loser_canon, winner_mtime) = if local_wins {
            (&live.canonical_bytes, &vault.raw_bytes, live.mtime_secs)
        } else {
            (&vault.raw_bytes, &live.canonical_bytes, vault.mtime_secs)
        };

        // 1. Preserve the losing copy safely as a conflict artifact in Vault and live.
        atomic_write_bytes(&conflict_vault_path, loser_canon)?;
        self.write_vault_entry_to_live(&conflict_rel, loser_canon)?;

        // 2. Apply the winning version to both Vault and live.
        atomic_write_bytes(&vault.vault_path, winner_canon)?;
        if !local_wins {
            self.write_vault_entry_to_live(rel_path, winner_canon)?;
        }

        // 3. Update manifest for both main and conflict copy so neither is spuriously deleted.
        let winner_lf = canonicalize_text_lf(winner_canon);
        let loser_lf = canonicalize_text_lf(loser_canon);
        state.manifest.insert(
            rel_path.to_string(),
            manifest_entry_from_bytes(&winner_lf, winner_mtime),
        );
        state.manifest.insert(
            conflict_rel.clone(),
            manifest_entry_from_bytes(&loser_lf, now.timestamp()),
        );

        let record = ConflictRecord {
            relative_path: rel_path.to_string(),
            conflict_copy_path: conflict_rel,
            detected_at: now,
            source_os: self.os.as_str().to_string(),
            resolved: false,
        };
        state.conflicts.push(record.clone());
        report.updated += 1;
        Ok(record)
    }

    fn write_vault_entry_to_live(&self, rel_path: &str, vault_bytes: &[u8]) -> Result<()> {
        let live_path = self.live_abs_path(rel_path)?;
        let final_bytes = if PathMapper::is_mappable_file(&live_path) {
            match std::str::from_utf8(vault_bytes) {
                Ok(text) => self.mapper.denormalize_file(&live_path, text)?.into_bytes(),
                Err(_) => vault_bytes.to_vec(),
            }
        } else {
            vault_bytes.to_vec()
        };
        atomic_write_bytes(&live_path, &final_bytes)
    }

    fn scan_live_files(&self, report: &mut SyncReport) -> Result<BTreeMap<String, LiveFileRecord>> {
        let mut files = BTreeMap::new();
        let scope = &self.config.scope;

        if scope.sync_knowledge {
            self.collect_live_dir(
                &self.paths.antigravity_dir.join("knowledge"),
                "knowledge",
                None,
                &mut files,
                report,
            )?;
        }

        if scope.sync_brain_artifacts {
            // Max depth 2: brain/<uuid>/<artifact_file>
            self.collect_live_dir(
                &self.paths.antigravity_dir.join("brain"),
                "brain",
                Some(2),
                &mut files,
                report,
            )?;
        }

        if scope.sync_annotations_and_titles {
            self.collect_live_dir(
                &self.paths.antigravity_dir.join("annotations"),
                "annotations",
                None,
                &mut files,
                report,
            )?;
            self.collect_live_dir(
                &self.paths.antigravity_dir.join("chapter_titles"),
                "chapter_titles",
                None,
                &mut files,
                report,
            )?;
        }

        if scope.sync_global_rules {
            self.collect_live_single_file(
                &self.paths.gemini_config_dir.join("GEMINI.md"),
                "config/GEMINI.md",
                &mut files,
                report,
            )?;
            self.collect_live_single_file(
                &self.paths.gemini_config_dir.join("AGENTS.md"),
                "config/AGENTS.md",
                &mut files,
                report,
            )?;
            self.collect_live_dir(
                &self.paths.gemini_config_dir.join("skills"),
                "config/skills",
                None,
                &mut files,
                report,
            )?;
            self.collect_live_dir(
                &self.paths.gemini_config_dir.join("rules"),
                "config/rules",
                None,
                &mut files,
                report,
            )?;
        }

        if scope.sync_mcp_config {
            // Always operate on the canonical config target (preserving symlinks in antigravity/).
            self.collect_live_single_file(
                &self.paths.gemini_config_dir.join("mcp_config.json"),
                "config/mcp_config.json",
                &mut files,
                report,
            )?;
        }

        Ok(files)
    }

    fn collect_live_single_file(
        &self,
        live_path: &Path,
        vault_rel: &str,
        out: &mut BTreeMap<String, LiveFileRecord>,
        report: &mut SyncReport,
    ) -> Result<()> {
        if !live_path.is_file() {
            return Ok(());
        }
        let size = fs::metadata(live_path).map(|m| m.len()).ok();
        match self.exclusions.evaluate(vault_rel, size) {
            ExclusionDecision::Include => {
                let record = self.read_live_record(live_path)?;
                out.insert(vault_rel.to_string(), record);
            }
            ExclusionDecision::Exclude(_) => {
                report.skipped += 1;
            }
            ExclusionDecision::ExcludeTooLarge {
                size_bytes,
                max_bytes,
            } => {
                report.skipped += 1;
                report.warnings.push(format!(
                    "Skipped oversized file {vault_rel} ({size_bytes} bytes > limit {max_bytes} bytes)"
                ));
            }
        }
        Ok(())
    }

    fn collect_live_dir(
        &self,
        root: &Path,
        vault_prefix: &str,
        max_depth: Option<usize>,
        out: &mut BTreeMap<String, LiveFileRecord>,
        report: &mut SyncReport,
    ) -> Result<()> {
        if !root.is_dir() {
            return Ok(());
        }

        let mut walker = WalkDir::new(root).follow_links(false);
        if let Some(d) = max_depth {
            walker = walker.max_depth(d);
        }

        for entry in walker.into_iter().filter_entry(|e| {
            // Prune excluded heavy directories early so we never walk 60k scratch/log files.
            if e.depth() == 0 {
                return true;
            }
            if e.file_type().is_dir() {
                let name = e.file_name().to_string_lossy();
                return !matches!(
                    name.as_ref(),
                    ".system_generated"
                        | "scratch"
                        | ".tempmediaStorage"
                        | "browser_sandbox"
                        | ".user_uploaded"
                        | "node_modules"
                        | ".git"
                );
            }
            true
        }) {
            let entry = match entry {
                Ok(e) => e,
                Err(_) => continue,
            };
            if !entry.file_type().is_file() {
                continue;
            }
            let rel_inside = match entry.path().strip_prefix(root) {
                Ok(r) => r,
                Err(_) => continue,
            };
            let rel_str = format!(
                "{vault_prefix}/{}",
                rel_inside.to_string_lossy().replace('\\', "/")
            );
            self.collect_live_single_file(entry.path(), &rel_str, out, report)?;
        }

        Ok(())
    }

    fn read_live_record(&self, live_path: &Path) -> Result<LiveFileRecord> {
        let raw_bytes = fs::read(live_path).map_err(|e| AgySyncError::io_path(live_path, e))?;
        let mtime_secs = file_mtime_unix_secs(live_path);

        let (canonical_bytes, was_redacted) = if PathMapper::is_mappable_file(live_path) {
            match std::str::from_utf8(&raw_bytes) {
                Ok(text) => {
                    let mapped = self.mapper.normalize_file(live_path, text)?;
                    let sanitized = self.sanitizer.sanitize_str(&mapped);
                    let redacted = sanitized.was_redacted();
                    (
                        canonicalize_text_lf(sanitized.content.as_bytes()).into_owned(),
                        redacted,
                    )
                }
                Err(_) => (raw_bytes, false),
            }
        } else {
            let (sanitized_bytes, hits) = self.sanitizer.sanitize_bytes(&raw_bytes);
            (
                canonicalize_text_lf(&sanitized_bytes).into_owned(),
                !hits.is_empty(),
            )
        };

        let canonical_sha256 = sha256_bytes(&canonical_bytes);
        Ok(LiveFileRecord {
            live_path: live_path.to_path_buf(),
            canonical_bytes,
            canonical_sha256,
            mtime_secs,
            was_redacted,
        })
    }

    fn scan_vault_files(&self, report: &mut SyncReport) -> Result<BTreeMap<String, VaultFileRecord>> {
        let mut files = BTreeMap::new();
        if !self.paths.vault_dir.is_dir() {
            return Ok(files);
        }

        for entry in WalkDir::new(&self.paths.vault_dir)
            .follow_links(false)
            .into_iter()
            .filter_entry(|e| e.depth() == 0 || e.file_name() != ".git")
        {
            let entry = match entry {
                Ok(e) => e,
                Err(_) => continue,
            };
            if !entry.file_type().is_file() {
                continue;
            }
            let rel = match entry.path().strip_prefix(&self.paths.vault_dir) {
                Ok(r) => r.to_string_lossy().replace('\\', "/"),
                Err(_) => continue,
            };
            if rel == ".gitignore" || !self.is_vault_path_in_scope(&rel) {
                continue;
            }

            let size = entry.metadata().map(|m| m.len()).ok();
            match self.exclusions.evaluate(&rel, size) {
                ExclusionDecision::Include => {
                    let raw_bytes = fs::read(entry.path())
                        .map_err(|e| AgySyncError::io_path(entry.path(), e))?;
                    let sha256 = sha256_bytes(&canonicalize_text_lf(&raw_bytes));
                    let mtime_secs = file_mtime_unix_secs(entry.path());
                    files.insert(
                        rel,
                        VaultFileRecord {
                            vault_path: entry.path().to_path_buf(),
                            raw_bytes,
                            sha256,
                            mtime_secs,
                        },
                    );
                }
                ExclusionDecision::Exclude(_) => {
                    report.skipped += 1;
                }
                ExclusionDecision::ExcludeTooLarge {
                    size_bytes,
                    max_bytes,
                } => {
                    report.skipped += 1;
                    report.warnings.push(format!(
                        "Skipped oversized Vault file {rel} ({size_bytes} bytes > limit {max_bytes} bytes)"
                    ));
                }
            }
        }

        Ok(files)
    }

    fn is_vault_path_in_scope(&self, rel: &str) -> bool {
        let s = &self.config.scope;
        if rel.starts_with("knowledge/") {
            return s.sync_knowledge;
        }
        if rel.starts_with("brain/") {
            return s.sync_brain_artifacts;
        }
        if rel.starts_with("annotations/") || rel.starts_with("chapter_titles/") {
            return s.sync_annotations_and_titles;
        }
        if rel == "config/mcp_config.json" {
            return s.sync_mcp_config;
        }
        if rel == "config/GEMINI.md"
            || rel == "config/AGENTS.md"
            || rel.starts_with("config/skills/")
            || rel.starts_with("config/rules/")
        {
            return s.sync_global_rules;
        }
        false
    }

    fn vault_abs_path(&self, rel_path: &str) -> PathBuf {
        let mut p = self.paths.vault_dir.clone();
        for seg in rel_path.split('/') {
            p.push(seg);
        }
        p
    }

    fn live_abs_path(&self, rel_path: &str) -> Result<PathBuf> {
        if let Some(rest) = rel_path.strip_prefix("config/") {
            let mut p = self.paths.gemini_config_dir.clone();
            for seg in rest.split('/') {
                p.push(seg);
            }
            return Ok(p);
        }
        if rel_path.starts_with("knowledge/")
            || rel_path.starts_with("brain/")
            || rel_path.starts_with("annotations/")
            || rel_path.starts_with("chapter_titles/")
        {
            let mut p = self.paths.antigravity_dir.clone();
            for seg in rel_path.split('/') {
                p.push(seg);
            }
            return Ok(p);
        }
        Err(AgySyncError::Config(format!(
            "Vault path outside supported sync scope: {rel_path}"
        )))
    }
}

/// Normalize CRLF -> LF for valid UTF-8 text payloads (without NUL bytes) so line-ending
/// differences between Windows and Unix never cause spurious conflicts or mismatched hashes.
fn canonicalize_text_lf(bytes: &[u8]) -> Cow<'_, [u8]> {
    if !bytes.contains(&b'\r') || bytes.contains(&0) {
        return Cow::Borrowed(bytes);
    }
    let Ok(text) = std::str::from_utf8(bytes) else {
        return Cow::Borrowed(bytes);
    };
    if !text.contains("\r\n") {
        return Cow::Borrowed(bytes);
    }
    Cow::Owned(text.replace("\r\n", "\n").into_bytes())
}

/// Include `config.default_projects_dir` as a synthetic `projects` workspace mapping when no
/// explicit `projects` alias is registered in `config.workspaces`, so `{{AGY_WS:projects}}`
/// tokens in Vault round-trip cleanly across machines and fresh installs.
pub fn effective_workspaces_for_mapping(config: &SyncConfig) -> Vec<crate::models::WorkspaceMapping> {
    let mut out = config.workspaces.clone();
    if let Some(dir) = &config.default_projects_dir {
        let has_projects_alias = out.iter().any(|w| w.alias.eq_ignore_ascii_case("projects"));
        if !has_projects_alias && !dir.as_os_str().is_empty() {
            out.push(crate::models::WorkspaceMapping {
                alias: "projects".to_string(),
                local_path: dir.clone(),
                project_id: None,
                last_synced_sha256: None,
                last_synced_at_unix_secs: None,
            });
        }
    }
    out
}

/// Generate a conflict copy path preserving the original file extension:
/// `knowledge/notes.md` -> `knowledge/notes.conflict-windows-20261216T071500Z.md`.
pub fn conflict_copy_rel_path(rel_path: &str, os: OsKind, at: DateTime<Utc>) -> String {
    let ts = at.format("%Y%m%dT%H%M%SZ");
    let suffix = format!(".conflict-{}-{ts}", os.as_str());

    let (dir, filename) = match rel_path.rsplit_once('/') {
        Some((d, f)) => (Some(d), f),
        None => (None, rel_path),
    };

    let new_name = match filename.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => format!("{stem}{suffix}.{ext}"),
        _ => format!("{filename}{suffix}"),
    };

    match dir {
        Some(d) => format!("{d}/{new_name}"),
        None => new_name,
    }
}

fn cleanup_empty_parents(deleted_file: &Path, stop_at: &Path) {
    let mut cur = deleted_file.parent();
    while let Some(dir) = cur {
        if dir == stop_at || !dir.starts_with(stop_at) {
            break;
        }
        if fs::remove_dir(dir).is_err() {
            break;
        }
        cur = dir.parent();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::WorkspaceMapping;
    use chrono::TimeZone;
    use tempfile::TempDir;

    struct FixedClock(DateTime<Utc>);
    impl Clock for FixedClock {
        fn now(&self) -> DateTime<Utc> {
            self.0
        }
    }

    fn setup_machine(
        root: &Path,
        name: &str,
        vault_dir: &Path,
        ws_path: &str,
    ) -> (AppPaths, SyncConfig, SyncState) {
        let home = root.join(name);
        let gemini = home.join(".gemini");
        let agysync = home.join(".agysync");
        let mut paths = AppPaths::from_roots(home.clone(), gemini, agysync);
        paths.vault_dir = vault_dir.to_path_buf();

        let mut cfg = SyncConfig::default();
        cfg.scope.sync_mcp_config = true;
        cfg.workspaces.push(WorkspaceMapping {
            alias: "app".to_string(),
            local_path: PathBuf::from(ws_path),
            project_id: None,
            last_synced_sha256: None,
            last_synced_at_unix_secs: None,
        });
        (paths, cfg, SyncState::default())
    }

    #[test]
    fn two_machines_create_edit_delete_redact_and_resolve_conflicts_safely() {
        let tmp = TempDir::new().unwrap();
        let shared_vault = tmp.path().join("shared_vault");
        let clock = FixedClock(Utc.with_ymd_and_hms(2026, 12, 16, 7, 30, 0).unwrap());

        let (paths_a, cfg_a, mut state_a) =
            setup_machine(tmp.path(), "win_home", &shared_vault, r"D:\PROJECTS\MyApp");
        let (paths_b, cfg_b, mut state_b) =
            setup_machine(tmp.path(), "linux_home", &shared_vault, "/home/dev/MyApp");

        let engine_a = VaultSyncEngine::new(paths_a.clone(), cfg_a, OsKind::Windows).unwrap();
        let engine_b = VaultSyncEngine::new(paths_b.clone(), cfg_b, OsKind::Linux).unwrap();

        // 1. Machine A creates knowledge + brain artifact + excluded temp log + secret in note.
        let note_a = paths_a.antigravity_dir.join("knowledge/arch.md");
        atomic_write_str(
            &note_a,
            "Workspace: D:\\PROJECTS\\MyApp\\src\\main.rs\nKey: gsk_1234567890abcdefghijklmnop\n",
        )
        .unwrap();

        let brain_plan_a = paths_a
            .antigravity_dir
            .join("brain/conv-1/implementation_plan.md");
        atomic_write_str(&brain_plan_a, "# Plan\nInitial design").unwrap();

        // Excluded files that MUST NOT reach the Vault
        atomic_write_str(
            &paths_a
                .antigravity_dir
                .join("brain/conv-1/.system_generated/logs/transcript.jsonl"),
            "{\"huge\":true}\n",
        )
        .unwrap();
        atomic_write_bytes(
            &paths_a.antigravity_dir.join("brain/conv-1/capture.png"),
            &[0x89, 0x50, 0x4e, 0x47],
        )
        .unwrap();

        let rep_push_a = engine_a.export_to_vault(&mut state_a, &clock).unwrap();
        assert_eq!(rep_push_a.copied, 2);
        assert_eq!(rep_push_a.redacted_files, 1);

        // Verify live file on Machine A was NEVER mutated in-place (still has real secret!).
        let live_a_text = fs::read_to_string(&note_a).unwrap();
        assert!(live_a_text.contains("gsk_1234567890abcdefghijklmnop"));

        // Verify Vault copy IS redacted and canonicalized, and excluded files are absent.
        let vault_note = fs::read_to_string(shared_vault.join("knowledge/arch.md")).unwrap();
        assert!(vault_note.contains("{{AGY_WS:app}}/src/main.rs"));
        assert!(vault_note.contains("[REDACTED_BY_AGYSYNC]"));
        assert!(!vault_note.contains("gsk_"));
        assert!(!shared_vault.join("brain/conv-1/capture.png").exists());
        assert!(!shared_vault
            .join("brain/conv-1/.system_generated/logs/transcript.jsonl")
            .exists());

        // 2. Machine B pulls from Vault -> receives translated Linux paths!
        let rep_pull_b = engine_b.import_from_vault(&mut state_b, &clock).unwrap();
        assert_eq!(rep_pull_b.copied, 2);

        let note_b = paths_b.antigravity_dir.join("knowledge/arch.md");
        let live_b_text = fs::read_to_string(&note_b).unwrap();
        assert!(live_b_text.contains("/home/dev/MyApp/src/main.rs"));

        // 3. Machine B deletes `implementation_plan.md` -> pushes -> Machine A pulls deletion.
        fs::remove_file(
            paths_b
                .antigravity_dir
                .join("brain/conv-1/implementation_plan.md"),
        )
        .unwrap();
        let rep_push_b = engine_b.export_to_vault(&mut state_b, &clock).unwrap();
        assert_eq!(rep_push_b.deleted, 1);
        assert!(!shared_vault
            .join("brain/conv-1/implementation_plan.md")
            .exists());

        let rep_pull_a = engine_a.import_from_vault(&mut state_a, &clock).unwrap();
        assert_eq!(rep_pull_a.deleted, 1);
        assert!(!brain_plan_a.exists());

        // 4. Simultaneous offline edit on BOTH machines -> conflict preserved without data loss!
        atomic_write_str(&note_b, "Linux offline edit v2\n").unwrap();
        engine_b.export_to_vault(&mut state_b, &clock).unwrap();

        atomic_write_str(&note_a, "Windows offline edit v2\n").unwrap();
        let rep_conflict_a = engine_a.import_from_vault(&mut state_a, &clock).unwrap();
        assert_eq!(rep_conflict_a.conflicts.len(), 1);

        let conflict = &rep_conflict_a.conflicts[0];
        assert_eq!(conflict.relative_path, "knowledge/arch.md");
        assert!(conflict
            .conflict_copy_path
            .starts_with("knowledge/arch.conflict-windows-20261216T073000Z.md"));
        assert!(paths_a
            .antigravity_dir
            .join(&conflict.conflict_copy_path)
            .exists());
        assert!(shared_vault.join(&conflict.conflict_copy_path).exists());
    }

    #[test]
    fn crlf_in_vault_and_default_projects_dir_do_not_trigger_false_conflicts() {
        let tmp = TempDir::new().unwrap();
        let shared_vault = tmp.path().join("vault");
        let projects_root = tmp.path().join("PROJECTS");
        let home = tmp.path().join("home");
        let paths = AppPaths::from_roots(
            home.clone(),
            home.join(".gemini"),
            home.join(".agysync"),
        );
        let mut paths_with_vault = paths.clone();
        paths_with_vault.vault_dir = shared_vault.clone();

        // Empty `workspaces`, only `default_projects_dir` configured (same as fresh onboarding).
        let cfg = SyncConfig {
            default_projects_dir: Some(projects_root.clone()),
            ..Default::default()
        };

        let engine = VaultSyncEngine::new(paths_with_vault, cfg, OsKind::Windows).unwrap();
        let clock = FixedClock(Utc.with_ymd_and_hms(2026, 12, 17, 13, 30, 0).unwrap());

        // Vault has CRLF blobs AND {{AGY_WS:projects}} token (simulating Windows autocrlf clone).
        atomic_write_str(
            &shared_vault.join("brain/conv-1/plan.md"),
            "# Plan\r\nPath: {{AGY_WS:projects}}/MyApp/README.md\r\n",
        )
        .unwrap();
        atomic_write_str(
            &shared_vault.join("brain/conv-1/plan.md.metadata.json"),
            "{\r\n  \"summary\": \"ok\",\r\n  \"userFacing\": true\r\n}",
        )
        .unwrap();
        atomic_write_str(
            &shared_vault.join("annotations/conv-1.pbtxt"),
            "title:\"Demo\"\r\n",
        )
        .unwrap();

        // Live has equivalent LF files and concrete local path.
        atomic_write_str(
            &paths.antigravity_dir.join("brain/conv-1/plan.md"),
            &format!(
                "# Plan\nPath: {}\\MyApp\\README.md\n",
                projects_root.to_string_lossy()
            ),
        )
        .unwrap();
        atomic_write_str(
            &paths.antigravity_dir.join("brain/conv-1/plan.md.metadata.json"),
            "{\n  \"summary\": \"ok\",\n  \"userFacing\": true\n}",
        )
        .unwrap();
        atomic_write_str(
            &paths.antigravity_dir.join("annotations/conv-1.pbtxt"),
            "title:\"Demo\"\n",
        )
        .unwrap();

        // Empty manifest (fresh install / post-onboarding pull) MUST yield zero conflicts!
        let mut state = SyncState::default();
        let pull_rep = engine.import_from_vault(&mut state, &clock).unwrap();
        assert!(pull_rep.conflicts.is_empty(), "got unexpected conflicts: {:?}", pull_rep.conflicts);
        assert!(state.conflicts.is_empty());

        let push_rep = engine.export_to_vault(&mut state, &clock).unwrap();
        assert!(push_rep.conflicts.is_empty());
        assert_eq!(push_rep.updated, 0);
    }
}
