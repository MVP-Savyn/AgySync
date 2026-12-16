use crate::config::{atomic_write_str, AppPaths};
use crate::error::{AgySyncError, Result};
use crate::git_engine::{GitEngine, PushOutcome};
use crate::locking::SyncLock;
use crate::models::{BundleRecord, OsKind, SyncConfig, TransfersManifest};
use crate::vault_sync::SystemClock;
use std::fs;
use std::time::Duration;

/// Load `~/.agysync/vault/transfers.json`, returning an empty manifest if absent.
pub fn load_transfers_manifest(paths: &AppPaths) -> Result<TransfersManifest> {
    let file = paths.transfers_file();
    if !file.is_file() {
        return Ok(TransfersManifest::default());
    }
    let raw = fs::read_to_string(&file).map_err(|e| AgySyncError::io_path(&file, e))?;
    let clean = raw.trim_start_matches('\u{FEFF}').trim();
    if clean.is_empty() {
        return Ok(TransfersManifest::default());
    }
    Ok(serde_json::from_str(clean)?)
}

/// Persist `~/.agysync/vault/transfers.json` atomically.
pub fn save_transfers_manifest(paths: &AppPaths, manifest: &TransfersManifest) -> Result<()> {
    let serialized = serde_json::to_string_pretty(manifest)?;
    atomic_write_str(&paths.transfers_file(), &format!("{serialized}\n"))
}

/// Atomically upsert `new_bundle` under `{project_id}:{source_os}` in `vault/transfers.json`,
/// commit it in the Vault, and push to the remote Git repository.
///
/// Safety invariant: returns `Ok(previous_same_os_bundle)` ONLY after `git push` is confirmed.
/// If `git push` fails, restores the previous local `transfers.json` and returns `Err` so the
/// caller never deletes the previous remote bundle prematurely.
pub fn commit_and_push_bundle_record(
    paths: &AppPaths,
    config: &SyncConfig,
    token: Option<&str>,
    new_bundle: BundleRecord,
    allow_local_only: bool,
) -> Result<Option<BundleRecord>> {
    let effective = paths.with_config_overrides(config);
    // Serialize Vault git commits & pushes with SyncOrchestrator so background memory pushes
    // never race with `transfers.json` updates on the same branch.
    let _vault_lock = SyncLock::acquire_with_timeout(&effective, Duration::from_secs(30))?;

    let git = GitEngine::new(&effective.vault_dir);
    // Fast-path: skip repeated `git config` / `git remote` setup spawns when Vault repo is already ready.
    let needs_init = !git.is_repo()
        || (config.git.remote_url.is_some() && git.get_remote_url().is_none());
    if needs_init {
        git.ensure_initialized(&config.git.branch, config.git.remote_url.as_deref())?;
    }

    let mut manifest = load_transfers_manifest(&effective)?;
    let key = BundleRecord::retention_key(&new_bundle.project_id, &new_bundle.source_os);
    let mut previous = manifest.bundles.insert(key.clone(), new_bundle.clone());

    save_transfers_manifest(&effective, &manifest)?;

    let msg = format!(
        "bundle({}:{}): {} ({} bytes)",
        new_bundle.project_name, new_bundle.source_os, key, new_bundle.total_size_bytes
    );
    git.commit_all(&msg)?;

    // Optimistic single-roundtrip push first (avoids an unnecessary `git fetch` on every upload).
    // Only fall back to `pull_rebase` + re-merge + retry if the remote moved ahead concurrently.
    match git.push(&config.git.branch, token)? {
        PushOutcome::Pushed => Ok(previous),
        PushOutcome::NoRemote if allow_local_only => Ok(previous),
        PushOutcome::NoRemote => Err(AgySyncError::Transfer(
            "Vault has no Git remote configured; cannot confirm transfers.json push".to_string(),
        )),
        PushOutcome::OfflineOrFailed(first_reason) => {
            let _ = git.pull_rebase(
                &config.git.branch,
                OsKind::current().as_str(),
                &SystemClock,
                token,
            );
            // Re-verify our bundle entry survived rebase recovery (e.g. if another PC edited
            // `transfers.json` concurrently and rebase reset to `origin/<branch>`).
            let mut merged = load_transfers_manifest(&effective)?;
            let needs_recommit = merged.bundles.get(&key) != Some(&new_bundle);
            if needs_recommit {
                if let Some(prev_remote) = merged.bundles.insert(key.clone(), new_bundle.clone()) {
                    if prev_remote.archive_sha256 != new_bundle.archive_sha256 {
                        previous = Some(prev_remote);
                    }
                }
                save_transfers_manifest(&effective, &merged)?;
                git.commit_all(&msg)?;
            }

            match git.push(&config.git.branch, token)? {
                PushOutcome::Pushed => Ok(previous),
                PushOutcome::NoRemote if allow_local_only => Ok(previous),
                PushOutcome::NoRemote => Err(AgySyncError::Transfer(
                    "Vault has no Git remote configured; cannot confirm transfers.json push"
                        .to_string(),
                )),
                PushOutcome::OfflineOrFailed(reason) => Err(AgySyncError::Transfer(format!(
                    "Failed to push transfers.json to Vault remote (previous remote bundle preserved): {reason} (initial: {first_reason})"
                ))),
            }
        }
    }
}
