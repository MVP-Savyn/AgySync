use crate::config::{
    atomic_write_str, current_machine_name, effective_machine_name, is_bundle_from_current_machine,
    AppPaths,
};
use crate::error::{AgySyncError, Result};
use crate::git_engine::{GitEngine, PushOutcome};
use crate::locking::SyncLock;
use crate::models::{BundleRecord, MachineRecord, OsKind, SyncConfig, TransfersManifest};
use crate::vault_sync::SystemClock;
use chrono::Utc;
use std::collections::BTreeSet;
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
/// If `git push` fails, returns `Err` so the caller never deletes the previous remote bundle prematurely.
pub fn commit_and_push_bundle_record(
    paths: &AppPaths,
    config: &SyncConfig,
    token: Option<&str>,
    new_bundle: BundleRecord,
    allow_local_only: bool,
) -> Result<Option<BundleRecord>> {
    let mut results = commit_and_push_bundle_records_batch(
        paths,
        config,
        token,
        &[new_bundle],
        allow_local_only,
    )?;
    Ok(results.pop().and_then(|(_, prev)| prev))
}

/// Atomically upsert a batch of `new_bundles` in `vault/transfers.json`, commit ONCE,
/// and confirm a single `git push` to the remote Vault repository.
///
/// Eliminates N-1 redundant HTTPS Git push roundtrips when uploading multiple projects while
/// strictly preserving the per-OS retention invariant: returns previous same-OS bundles ONLY
/// after `git push` succeeds.
pub fn commit_and_push_bundle_records_batch(
    paths: &AppPaths,
    config: &SyncConfig,
    token: Option<&str>,
    new_bundles: &[BundleRecord],
    allow_local_only: bool,
) -> Result<Vec<(BundleRecord, Option<BundleRecord>)>> {
    if new_bundles.is_empty() {
        return Ok(Vec::new());
    }

    let effective = paths.with_config_overrides(config);
    // Serialize Vault git commits & pushes with SyncOrchestrator so background memory pushes
    // never race with `transfers.json` updates on the same branch.
    let _vault_lock = SyncLock::acquire_with_timeout(&effective, Duration::from_secs(30))?;

    let branch = config.branch_for(effective.session);
    let git = GitEngine::new(&effective.vault_dir);
    // Fast-path: skip repeated `git config` / `git remote` setup spawns when Vault repo is already ready.
    let needs_init = !git.is_repo()
        || (config.git.remote_url.is_some() && git.get_remote_url().is_none());
    if needs_init {
        git.ensure_initialized(branch, config.git.remote_url.as_deref())?;
    }

    let mut manifest = load_transfers_manifest(&effective)?;
    let mut previous_map: Vec<(BundleRecord, Option<BundleRecord>)> =
        Vec::with_capacity(new_bundles.len());
    for bundle in new_bundles {
        let key = BundleRecord::retention_key(&bundle.project_id, &bundle.source_os);
        let prev = manifest.bundles.insert(key, bundle.clone());
        previous_map.push((bundle.clone(), prev));
        upsert_machine_from_bundle(&mut manifest, bundle);
    }

    save_transfers_manifest(&effective, &manifest)?;

    let msg = if new_bundles.len() == 1 {
        let b = &new_bundles[0];
        let key = BundleRecord::retention_key(&b.project_id, &b.source_os);
        format!(
            "bundle({}:{}): {} ({} bytes)",
            b.project_name, b.source_os, key, b.total_size_bytes
        )
    } else {
        let names = new_bundles
            .iter()
            .map(|b| b.project_name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        format!("bundles({}): {}", new_bundles.len(), names)
    };
    git.commit_all(&msg)?;

    // Optimistic single-roundtrip push first (avoids an unnecessary `git fetch` on every upload).
    // Only fall back to `pull_rebase` + re-merge + retry if the remote moved ahead concurrently.
    match git.push(branch, token)? {
        PushOutcome::Pushed => Ok(previous_map),
        PushOutcome::NoRemote if allow_local_only => Ok(previous_map),
        PushOutcome::NoRemote => Err(AgySyncError::Transfer(
            "Vault has no Git remote configured; cannot confirm transfers.json push".to_string(),
        )),
        PushOutcome::OfflineOrFailed(first_reason) => {
            let _pull = git.pull_rebase(
                branch,
                OsKind::current().as_str(),
                &SystemClock,
                token,
            );
            // Re-verify all batch entries survived rebase recovery without clobbering newer remote bundles.
            let mut merged = load_transfers_manifest(&effective)?;
            let mut needs_recommit = false;
            for (bundle, prev_slot) in &mut previous_map {
                let key = BundleRecord::retention_key(&bundle.project_id, &bundle.source_os);
                if merged.bundles.get(&key) != Some(bundle) {
                    let remote_is_newer = merged
                        .bundles
                        .get(&key)
                        .is_some_and(|remote| remote.created_at > bundle.created_at);
                    if !remote_is_newer {
                        needs_recommit = true;
                        if let Some(prev_remote) = merged.bundles.insert(key, bundle.clone()) {
                            if prev_remote.archive_sha256 != bundle.archive_sha256 {
                                *prev_slot = Some(prev_remote);
                            }
                        }
                    } else {
                        // A newer same-OS bundle already landed remotely; do not delete it.
                        *prev_slot = None;
                    }
                }
                if upsert_machine_from_bundle(&mut merged, bundle) {
                    needs_recommit = true;
                }
            }
            if needs_recommit {
                save_transfers_manifest(&effective, &merged)?;
                git.commit_all(&msg)?;
            }

            match git.push(branch, token)? {
                PushOutcome::Pushed => Ok(previous_map),
                PushOutcome::NoRemote if allow_local_only => Ok(previous_map),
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

fn upsert_machine_from_bundle(manifest: &mut TransfersManifest, bundle: &BundleRecord) -> bool {
    let Some(mid) = bundle
        .machine_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return false;
    };
    let entry = manifest
        .machines
        .entry(mid.to_string())
        .or_insert_with(|| MachineRecord {
            machine_id: mid.to_string(),
            machine_name: bundle.machine_name.clone(),
            os: bundle.source_os.clone(),
            last_seen_at: bundle.created_at,
            project_ids: BTreeSet::new(),
        });
    let mut changed = false;
    if entry.machine_name != bundle.machine_name {
        entry.machine_name = bundle.machine_name.clone();
        changed = true;
    }
    if entry.os != bundle.source_os {
        entry.os = bundle.source_os.clone();
        changed = true;
    }
    if entry.project_ids.insert(bundle.project_id.clone()) {
        changed = true;
    }
    if bundle.created_at > entry.last_seen_at {
        entry.last_seen_at = bundle.created_at;
        changed = true;
    }
    changed
}

/// Record the current computer's permanent name, OS, and present local `project_ids`
/// inside `vault/transfers.json` (and push only when the set or machine name changed).
pub fn record_local_machine_presence(
    paths: &AppPaths,
    config: &SyncConfig,
    token: Option<&str>,
    machine_id: &str,
    local_project_ids: &BTreeSet<String>,
) -> Result<bool> {
    let effective = paths.with_config_overrides(config);
    let _vault_lock = SyncLock::acquire_with_timeout(&effective, Duration::from_secs(10))?;

    let git = GitEngine::new(&effective.vault_dir);
    if !git.is_repo() {
        return Ok(false);
    }

    let mut manifest = load_transfers_manifest(&effective)?;
    let machine_name = effective_machine_name(config);
    let os_hostname = current_machine_name();
    let current_os_enum = OsKind::current();
    let current_os = current_os_enum.as_str().to_string();

    // 1. Fold any migrated previous random machine IDs into the real hardware ID.
    let mut reconciled = false;
    for old_id in &config.previous_machine_ids {
        if old_id != machine_id && manifest.machines.remove(old_id).is_some() {
            reconciled = true;
        }
    }

    // 2. Re-stamp any bundles from this physical desktop (including legacy `machine_id: None`
    //    or pre-migration random IDs) with the real hardware ID and permanent display name.
    let active_self_names: BTreeSet<String> = manifest
        .bundles
        .values()
        .filter(|b| {
            local_project_ids.contains(&b.project_id)
                && is_bundle_from_current_machine(
                    b,
                    machine_id,
                    config,
                    &os_hostname,
                    current_os_enum,
                )
        })
        .map(|b| b.project_name.trim().to_ascii_lowercase())
        .collect();

    let mut superseded_keys = Vec::new();
    for (key, bundle) in &mut manifest.bundles {
        if is_bundle_from_current_machine(
            bundle,
            machine_id,
            config,
            &os_hostname,
            current_os_enum,
        ) {
            if !local_project_ids.contains(&bundle.project_id)
                && active_self_names.contains(&bundle.project_name.trim().to_ascii_lowercase())
            {
                superseded_keys.push(key.clone());
                continue;
            }
            if bundle.machine_id.as_deref() != Some(machine_id) {
                bundle.machine_id = Some(machine_id.to_string());
                reconciled = true;
            }
            if bundle.machine_name != machine_name {
                bundle.machine_name = machine_name.clone();
                reconciled = true;
            }
        }
    }
    for key in superseded_keys {
        if manifest.bundles.remove(&key).is_some() {
            reconciled = true;
        }
    }

    let unarchived = manifest.archived_machine_ids.remove(machine_id);
    let unchanged = !reconciled
        && !unarchived
        && manifest.machines.get(machine_id).is_some_and(|existing| {
            existing.machine_name == machine_name
                && existing.os == current_os
                && &existing.project_ids == local_project_ids
        });
    if unchanged {
        return Ok(false);
    }

    manifest.machines.insert(
        machine_id.to_string(),
        MachineRecord {
            machine_id: machine_id.to_string(),
            machine_name: machine_name.clone(),
            os: current_os,
            last_seen_at: Utc::now(),
            project_ids: local_project_ids.clone(),
        },
    );
    save_transfers_manifest(&effective, &manifest)?;
    let msg = format!(
        "machine({machine_name}): sync {} project(s)",
        local_project_ids.len()
    );
    git.commit_all(&msg)?;
    let _ = git.push(config.branch_for(effective.session), token);
    Ok(true)
}

/// Archive/retire an old machine from `vault/transfers.json` without deleting any cloud project bundles.
pub fn archive_machine_in_manifest(
    paths: &AppPaths,
    config: &SyncConfig,
    token: Option<&str>,
    machine_id: &str,
) -> Result<bool> {
    let trimmed = machine_id.trim();
    if trimmed.is_empty() {
        return Ok(false);
    }
    let effective = paths.with_config_overrides(config);
    let _vault_lock = SyncLock::acquire_with_timeout(&effective, Duration::from_secs(10))?;

    let mut manifest = load_transfers_manifest(&effective)?;
    let removed = manifest.machines.remove(trimmed).is_some();
    let marked = manifest.archived_machine_ids.insert(trimmed.to_string());
    if !removed && !marked {
        return Ok(false);
    }

    save_transfers_manifest(&effective, &manifest)?;
    let git = GitEngine::new(&effective.vault_dir);
    if git.is_repo() {
        let msg = format!("machine({trimmed}): archive retired machine");
        git.commit_all(&msg)?;
        let _ = git.push(config.branch_for(effective.session), token);
    }
    Ok(true)
}
