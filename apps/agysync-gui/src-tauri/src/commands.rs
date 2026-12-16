use crate::tray::{
    ensure_in_process_upload_worker, update_tray_health, update_tray_with_tooltip,
};
use agysync_core::auth::{
    complete_github_setup, provision_github_vault, resolve_active_token_or_recover,
    resolve_github_client_id, resolve_github_client_secret, resolve_oauth_callback_port,
    resolve_oauth_exchange_url, store_authorized_user, supports_automatic_browser_oauth,
    DeviceCodeResponse, DevicePollResult, EnsureRepoResult, GitHubAuthClient, KeyringSecretStore,
    LoopbackOAuthServer, PkceParameters, SecretStore, FALLBACK_PUBLIC_GITHUB_CLIENT_ID,
};
use agysync_core::bundler::{
    extract_and_link_project, rewrite_antigravity_memory_paths, upsert_project_workspace_mapping,
    ExtractOptions, ExtractOutcome,
};
use agysync_core::config::{
    atomic_write_bytes, effective_machine_name, ensure_persisted_machine_id,
    is_bundle_from_current_machine, load_config, save_config, AppPaths,
};
use agysync_core::doctor::run_doctor;
use agysync_core::git_engine::{CommitSummary, GitEngine};
use agysync_core::hooks::{are_hooks_installed, install_hooks, uninstall_hooks};
use agysync_core::logging::log_diagnostic;
use agysync_core::manifest::{load_state, manifest_entry_from_bytes, save_state};
use agysync_core::models::{
    BundleProviderKind, BundleRecord, DiscoveredProject, DoctorReport, MachineRecord, OsKind,
    SyncConfig, SyncReport, SyncState, TrayHealth, UploadJob, UploadQueueFile,
};
use agysync_core::projects::{discover_projects, ProjectDiscoveryOptions};
use agysync_core::providers::{
    archive_machine_in_manifest, download_bundle_to_dir, is_github_remote_url,
    load_transfers_manifest, parse_github_owner_repo, record_local_machine_presence,
    BundleDownloadResult, GitHubReleasesClient, GofileClient, GofileDownloadOutcome,
    ResolvedGitHubLink, GOFILE_PRIVACY_WARNING,
};
use agysync_core::queue::{
    cancel_all_active_uploads, cancel_upload_job, dismiss_upload_job,
    enqueue_project_upload as core_enqueue_project_upload, grant_gofile_consent_and_retry,
    has_active_uploads, load_dirty_projects, load_upload_queue, recover_orphaned_jobs,
    retry_upload_job,
};
use agysync_core::skill::{install_skill, is_skill_installed, uninstall_skill};
use agysync_core::sync_orchestrator::SyncOrchestrator;
use agysync_core::vault_sync::{Clock, SystemClock};
use serde::Serialize;
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tauri::{AppHandle, Emitter};
use tempfile::TempDir;

#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

static ACTIVE_OAUTH_CANCEL: OnceLock<Mutex<Option<Arc<AtomicBool>>>> = OnceLock::new();

fn oauth_cancel_slot() -> &'static Mutex<Option<Arc<AtomicBool>>> {
    ACTIVE_OAUTH_CANCEL.get_or_init(|| Mutex::new(None))
}

#[derive(Debug, Serialize)]
pub struct DashboardSnapshot {
    pub config: SyncConfig,
    pub state: SyncState,
    pub authenticated: bool,
    pub github_avatar_url: Option<String>,
    pub hooks_installed: bool,
    pub skill_installed: bool,
    pub antigravity_detected: bool,
    pub onboarding_needed: bool,
    pub suggested_projects_dir: String,
    pub suggested_machine_name: String,
    pub gemini_dir: String,
    pub vault_dir: String,
    pub has_baked_client_id: bool,
    pub recent_commits: Vec<CommitSummary>,
    pub active_uploads: bool,
    pub upload_queue: UploadQueueFile,
    pub dirty_projects_count: usize,
}

#[derive(Debug, Serialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum OnboardingAuthStart {
    BrowserLoopback {
        authorize_url: String,
    },
    DeviceFlow {
        authorize_url: String,
        user_code: String,
        device_code: String,
        interval: u64,
    },
    SystemBrowserHelper,
}

#[derive(Debug, Clone, Serialize)]
pub struct OnboardingAuthEvent {
    pub ok: bool,
    pub username: Option<String>,
    pub canceled: bool,
    pub error: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct OnboardingDevicePoll {
    pub status: String,
    pub username: Option<String>,
    pub interval_secs: Option<u64>,
}

#[derive(Debug, Serialize)]
pub struct OnboardingAntigravityCheck {
    pub detected: bool,
    pub path: String,
}

#[derive(Debug, Serialize)]
pub struct OnboardingIntegrationResult {
    pub hooks_installed: bool,
    pub skill_installed: bool,
}

#[derive(Debug, Serialize)]
pub struct ProjectsOverview {
    pub current_os: OsKind,
    pub current_machine_id: String,
    pub current_machine_name: String,
    pub current_os_hostname: String,
    pub self_machine_ids: Vec<String>,
    pub machines: Vec<MachineRecord>,
    pub projects: Vec<DiscoveredProject>,
    pub remote_bundles: Vec<BundleRecord>,
    pub upload_queue: UploadQueueFile,
    pub dirty_project_ids: Vec<String>,
    pub active_uploads: bool,
    pub gofile_privacy_warning: String,
}

#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RestoreBundleResponse {
    Outcome {
        outcome: ExtractOutcome,
    },
    NeedsBrowserFallback {
        download_page: String,
        expected_filename: String,
        reason: String,
    },
}

fn err_str(e: impl std::fmt::Display) -> String {
    e.to_string()
}

/// Run blocking filesystem/Git/network work off Tauri's main UI thread so window dragging,
/// clicking, animations, and settings remain 100% responsive at all times.
async fn run_blocking<T, F>(f: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, String> + Send + 'static,
{
    tauri::async_runtime::spawn_blocking(f)
        .await
        .map_err(|e| format!("Error interno en segundo plano: {e}"))?
}

fn resolve_cli_binary_path() -> PathBuf {
    let exe_name = if cfg!(target_os = "windows") {
        "agysync-cli.exe"
    } else {
        "agysync-cli"
    };

    if let Ok(cur) = std::env::current_exe() {
        if let Some(dir) = cur.parent() {
            let sibling = dir.join(exe_name);
            if sibling.exists() {
                return sibling;
            }
        }
    }
    PathBuf::from(exe_name)
}

fn build_dashboard_snapshot_sync() -> Result<DashboardSnapshot, String> {
    let paths = AppPaths::detect().map_err(err_str)?;
    let config = load_config(&paths).map_err(err_str)?;
    let effective = paths.with_config_overrides(&config);
    let mut state = load_state(&effective).map_err(err_str)?;
    if config.paused {
        state.health = TrayHealth::Paused;
    }

    let store = KeyringSecretStore::default();
    let authenticated =
        resolve_active_token_or_recover(&store, config.auth.github_username.is_some()).is_some();
    let hooks_installed = are_hooks_installed(&effective).unwrap_or(false);
    let skill_installed = is_skill_installed(&effective);
    let antigravity_detected = effective.antigravity_dir.is_dir();
    let has_baked_client_id = resolve_github_client_id(&config.auth).is_ok();
    let _ = recover_orphaned_jobs(&effective);
    let upload_queue = load_upload_queue(&effective).unwrap_or_default();
    let active_uploads = upload_queue.jobs.iter().any(|j| j.status.is_active());
    let dirty_projects_count = load_dirty_projects(&effective)
        .map(|d| d.projects.len())
        .unwrap_or(0);

    let onboarding_needed = !config.has_completed_or_valid_setup(authenticated);
    let suggested_projects_dir = config
        .default_projects_dir
        .clone()
        .unwrap_or_else(|| effective.suggested_projects_dir())
        .to_string_lossy()
        .to_string();
    let suggested_machine_name = effective_machine_name(&config);

    let github_avatar_url = config
        .auth
        .github_avatar_url
        .clone()
        .or_else(|| {
            config
                .auth
                .github_username
                .as_ref()
                .map(|u| format!("https://github.com/{u}.png?size=240"))
        });

    Ok(DashboardSnapshot {
        config,
        state,
        authenticated,
        github_avatar_url,
        hooks_installed,
        skill_installed,
        antigravity_detected,
        onboarding_needed,
        suggested_projects_dir,
        suggested_machine_name,
        gemini_dir: effective.gemini_dir.to_string_lossy().to_string(),
        vault_dir: effective.vault_dir.to_string_lossy().to_string(),
        has_baked_client_id,
        recent_commits: Vec::new(),
        active_uploads,
        upload_queue,
        dirty_projects_count,
    })
}

#[tauri::command]
pub async fn get_dashboard_snapshot() -> Result<DashboardSnapshot, String> {
    run_blocking(build_dashboard_snapshot_sync).await
}

#[tauri::command]
pub async fn save_sync_config(app: AppHandle, config: SyncConfig) -> Result<SyncConfig, String> {
    run_blocking(move || {
        let paths = AppPaths::detect().map_err(err_str)?;
        save_config(&paths, &config).map_err(err_str)?;
        if config.paused {
            update_tray_health(&app, TrayHealth::Paused);
        }
        Ok(config)
    })
    .await
}

#[tauri::command]
pub async fn trigger_sync_now(app: AppHandle) -> Result<SyncReport, String> {
    update_tray_health(&app, TrayHealth::Syncing);
    run_blocking(move || {
        let result = (|| -> agysync_core::Result<SyncReport> {
            let paths = AppPaths::detect()?;
            let mut cfg = load_config(&paths)?;
            let machine_id = ensure_persisted_machine_id(&paths, &mut cfg);
            let store = KeyringSecretStore::default();
            let token =
                resolve_active_token_or_recover(&store, cfg.auth.github_username.is_some());
            let report = SyncOrchestrator::sync_now(
                &paths,
                &cfg,
                OsKind::current(),
                token.as_deref(),
                Duration::from_secs(10),
                &SystemClock,
            )?;
            if !cfg.paused && token.is_some() {
                let effective = paths.with_config_overrides(&cfg);
                let manifest = load_transfers_manifest(&effective).unwrap_or_default();
                let opts = ProjectDiscoveryOptions {
                    current_os: Some(OsKind::current().as_str().to_string()),
                    extra_excludes: cfg.transfers.extra_bundle_excludes.clone(),
                };
                if let Ok(projects) = discover_projects(&effective, &cfg, Some(&manifest), &opts) {
                    let local_ids: std::collections::BTreeSet<String> =
                        projects.into_iter().map(|p| p.project_id).collect();
                    let _ = record_local_machine_presence(
                        &effective,
                        &cfg,
                        token.as_deref(),
                        &machine_id,
                        &local_ids,
                    );
                }
            }
            Ok(report)
        })();

        match result {
            Ok(report) => {
                let health = if !report.conflicts.is_empty() {
                    TrayHealth::ConflictOrError
                } else if report.pending_remote_push {
                    TrayHealth::OfflineQueued
                } else {
                    TrayHealth::Synced
                };
                update_tray_health(&app, health);
                Ok(report)
            }
            Err(e) => {
                update_tray_health(&app, TrayHealth::ConflictOrError);
                Err(e.to_string())
            }
        }
    })
    .await
}

#[tauri::command]
pub async fn toggle_pause(app: AppHandle) -> Result<bool, String> {
    run_blocking(move || {
        let paths = AppPaths::detect().map_err(err_str)?;
        let mut cfg = load_config(&paths).map_err(err_str)?;
        cfg.paused = !cfg.paused;
        save_config(&paths, &cfg).map_err(err_str)?;
        update_tray_health(
            &app,
            if cfg.paused {
                TrayHealth::Paused
            } else {
                TrayHealth::Synced
            },
        );
        Ok(cfg.paused)
    })
    .await
}

#[tauri::command]
pub fn install_agysync_hooks() -> Result<String, String> {
    let paths = AppPaths::detect().map_err(err_str)?;
    let cfg = load_config(&paths).map_err(err_str)?;
    let effective = paths.with_config_overrides(&cfg);
    let cli_bin = resolve_cli_binary_path();
    install_hooks(&effective, &cli_bin).map_err(err_str)?;
    let _ = install_skill(&effective, &cli_bin);
    Ok(effective.hooks_file().to_string_lossy().to_string())
}

#[tauri::command]
pub fn uninstall_agysync_hooks() -> Result<bool, String> {
    let paths = AppPaths::detect().map_err(err_str)?;
    let cfg = load_config(&paths).map_err(err_str)?;
    let effective = paths.with_config_overrides(&cfg);
    uninstall_hooks(&effective).map_err(err_str)
}

#[tauri::command]
pub fn install_agysync_skill() -> Result<String, String> {
    let paths = AppPaths::detect().map_err(err_str)?;
    let cfg = load_config(&paths).map_err(err_str)?;
    let effective = paths.with_config_overrides(&cfg);
    let cli_bin = resolve_cli_binary_path();
    install_skill(&effective, &cli_bin).map_err(err_str)?;
    Ok(effective.skill_file().to_string_lossy().to_string())
}

#[tauri::command]
pub fn uninstall_agysync_skill() -> Result<bool, String> {
    let paths = AppPaths::detect().map_err(err_str)?;
    let cfg = load_config(&paths).map_err(err_str)?;
    let effective = paths.with_config_overrides(&cfg);
    uninstall_skill(&effective).map_err(err_str)
}

#[tauri::command]
pub fn run_environment_doctor() -> Result<DoctorReport, String> {
    let paths = AppPaths::detect().map_err(err_str)?;
    Ok(run_doctor(&paths))
}

#[tauri::command]
pub fn start_github_device_login(
    client_id_override: Option<String>,
) -> Result<DeviceCodeResponse, String> {
    let paths = AppPaths::detect().map_err(err_str)?;
    let mut cfg = load_config(&paths).map_err(err_str)?;
    if let Some(cid) = client_id_override {
        let trimmed = cid.trim().to_string();
        if !trimmed.is_empty() {
            cfg.auth.github_client_id = Some(trimmed);
            save_config(&paths, &cfg).map_err(err_str)?;
        }
    }
    let client_id = resolve_github_client_id(&cfg.auth)
        .unwrap_or_else(|_| FALLBACK_PUBLIC_GITHUB_CLIENT_ID.to_string());
    let client = GitHubAuthClient::new().map_err(err_str)?;
    client.start_device_flow(&client_id).map_err(err_str)
}

#[derive(Debug, Serialize)]
pub struct DevicePollStatus {
    pub status: String,
    pub repo: Option<EnsureRepoResult>,
    pub interval_secs: Option<u64>,
}

#[tauri::command]
pub fn poll_github_device_login(
    app: AppHandle,
    device_code: String,
) -> Result<DevicePollStatus, String> {
    let paths = AppPaths::detect().map_err(err_str)?;
    let mut cfg = load_config(&paths).map_err(err_str)?;
    let client_id = resolve_github_client_id(&cfg.auth)
        .unwrap_or_else(|_| FALLBACK_PUBLIC_GITHUB_CLIENT_ID.to_string());
    let client = GitHubAuthClient::new().map_err(err_str)?;

    match client
        .poll_device_token_once(&client_id, &device_code)
        .map_err(err_str)?
    {
        DevicePollResult::Authorized { access_token, .. } => {
            let store = KeyringSecretStore::default();
            let repo = complete_github_setup(&paths, &mut cfg, &client, &store, &access_token)
                .map_err(err_str)?;
            update_tray_health(&app, TrayHealth::Synced);
            Ok(DevicePollStatus {
                status: "authorized".to_string(),
                repo: Some(repo),
                interval_secs: None,
            })
        }
        DevicePollResult::AuthorizationPending => Ok(DevicePollStatus {
            status: "pending".to_string(),
            repo: None,
            interval_secs: None,
        }),
        DevicePollResult::SlowDown { interval_secs } => Ok(DevicePollStatus {
            status: "slow_down".to_string(),
            repo: None,
            interval_secs: Some(interval_secs),
        }),
        DevicePollResult::Expired => Ok(DevicePollStatus {
            status: "expired".to_string(),
            repo: None,
            interval_secs: None,
        }),
        DevicePollResult::AccessDenied => Ok(DevicePollStatus {
            status: "access_denied".to_string(),
            repo: None,
            interval_secs: None,
        }),
    }
}

#[tauri::command]
pub fn connect_with_pat(app: AppHandle, token: String) -> Result<EnsureRepoResult, String> {
    let trimmed = token.trim();
    if trimmed.is_empty() {
        return Err("El token no puede estar vacío".to_string());
    }
    let paths = AppPaths::detect().map_err(err_str)?;
    let mut cfg = load_config(&paths).map_err(err_str)?;
    let client = GitHubAuthClient::new().map_err(err_str)?;
    let store = KeyringSecretStore::default();
    let repo =
        complete_github_setup(&paths, &mut cfg, &client, &store, trimmed).map_err(err_str)?;
    update_tray_health(&app, TrayHealth::Synced);
    Ok(repo)
}

#[tauri::command]
pub fn connect_with_gh_cli(app: AppHandle) -> Result<EnsureRepoResult, String> {
    let out = Command::new("gh")
        .args(["auth", "token"])
        .output()
        .map_err(|e| format!("No se pudo ejecutar `gh auth token`: {e}"))?;
    if !out.status.success() {
        return Err(
            "GitHub CLI (`gh`) no tiene sesión activa. Ejecuta `gh auth login` primero."
                .to_string(),
        );
    }
    let token = String::from_utf8_lossy(&out.stdout).trim().to_string();
    connect_with_pat(app, token)
}

#[tauri::command]
pub async fn disconnect_github() -> Result<(), String> {
    run_blocking(|| {
        let store = KeyringSecretStore::default();
        store.delete_token().map_err(err_str)?;
        let paths = AppPaths::detect().map_err(err_str)?;
        let mut cfg = load_config(&paths).map_err(err_str)?;
        cfg.auth.github_username = None;
        cfg.auth.github_avatar_url = None;
        save_config(&paths, &cfg).map_err(err_str)?;
        Ok(())
    })
    .await
}

#[tauri::command]
pub fn resolve_conflict_item(
    app: AppHandle,
    relative_path: String,
    conflict_copy_path: String,
    strategy: String,
) -> Result<(), String> {
    let paths = AppPaths::detect().map_err(err_str)?;
    let cfg = load_config(&paths).map_err(err_str)?;
    let effective = paths.with_config_overrides(&cfg);
    let mut state = load_state(&effective).map_err(err_str)?;

    let vault_main = effective.vault_dir.join(&relative_path);
    let vault_conflict = effective.vault_dir.join(&conflict_copy_path);

    let live_resolve = |rel: &str| -> PathBuf {
        if let Some(rest) = rel.strip_prefix("config/") {
            effective.gemini_config_dir.join(rest)
        } else {
            effective.antigravity_dir.join(rel)
        }
    };

    let live_main = live_resolve(&relative_path);
    let live_conflict = live_resolve(&conflict_copy_path);

    match strategy.as_str() {
        "keep_main" => {
            let _ = fs::remove_file(&vault_conflict);
            let _ = fs::remove_file(&live_conflict);
            state.manifest.remove(&conflict_copy_path);
        }
        "use_conflict" => {
            let bytes = if vault_conflict.exists() {
                fs::read(&vault_conflict).map_err(err_str)?
            } else {
                fs::read(&live_conflict).map_err(err_str)?
            };
            atomic_write_bytes(&vault_main, &bytes).map_err(err_str)?;
            if live_conflict.exists() {
                let live_bytes = fs::read(&live_conflict).map_err(err_str)?;
                atomic_write_bytes(&live_main, &live_bytes).map_err(err_str)?;
            }
            let _ = fs::remove_file(&vault_conflict);
            let _ = fs::remove_file(&live_conflict);
            state.manifest.remove(&conflict_copy_path);
            state.manifest.insert(
                relative_path.clone(),
                manifest_entry_from_bytes(&bytes, SystemClock.now().timestamp()),
            );
        }
        "keep_both" => {
            // Preserve both files on disk and simply mark resolved.
        }
        other => return Err(format!("Estrategia desconocida: {other}")),
    }

    for item in &mut state.conflicts {
        if item.relative_path == relative_path && item.conflict_copy_path == conflict_copy_path {
            item.resolved = true;
        }
    }

    let unresolved = state.conflicts.iter().any(|c| !c.resolved);
    state.health = if unresolved {
        TrayHealth::ConflictOrError
    } else if state.pending_remote_push {
        TrayHealth::OfflineQueued
    } else {
        TrayHealth::Synced
    };
    save_state(&effective, &state).map_err(err_str)?;
    update_tray_health(&app, state.health);
    Ok(())
}

// ============================================================================
// Phase 5: Project Transfer, Hybrid Storage, Detached Queue & Safe Restoration
// ============================================================================

fn build_projects_overview_sync() -> Result<ProjectsOverview, String> {
    let paths = AppPaths::detect().map_err(err_str)?;
    let mut cfg = load_config(&paths).map_err(err_str)?;
    let current_machine_id = ensure_persisted_machine_id(&paths, &mut cfg);
    let current_machine_name = effective_machine_name(&cfg);
    let os_hostname = agysync_core::config::current_machine_name();
    let effective = paths.with_config_overrides(&cfg);
    let current_os = OsKind::current();

    let manifest = load_transfers_manifest(&effective).unwrap_or_default();
    let opts = ProjectDiscoveryOptions {
        current_os: Some(current_os.as_str().to_string()),
        extra_excludes: cfg.transfers.extra_bundle_excludes.clone(),
    };
    let projects =
        discover_projects(&effective, &cfg, Some(&manifest), &opts).unwrap_or_default();

    // Build unified machines catalog from `transfers.json.machines`, bundles, and this computer,
    // excluding archived machines and folding any migrated previous random IDs into this desktop's
    // real hardware ID.
    let archived = &manifest.archived_machine_ids;
    let mut self_machine_ids = vec![current_machine_id.clone()];
    for old_id in &cfg.previous_machine_ids {
        if !self_machine_ids.iter().any(|id| id == old_id) {
            self_machine_ids.push(old_id.clone());
        }
    }

    let mut machines_map: std::collections::BTreeMap<String, MachineRecord> = manifest
        .machines
        .iter()
        .filter(|(id, _)| {
            *id == &current_machine_id
                || (!archived.contains(id.as_str())
                    && !cfg.previous_machine_ids.iter().any(|old| old == id.as_str()))
        })
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    for bundle in manifest.bundles.values() {
        let mid = if is_bundle_from_current_machine(
            bundle,
            &current_machine_id,
            &cfg,
            &os_hostname,
            current_os,
        ) {
            current_machine_id.clone()
        } else {
            match bundle
                .machine_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(id) => id.to_string(),
                None => format!(
                    "legacy:{}:{}",
                    bundle.source_os,
                    bundle.machine_name.trim().to_ascii_lowercase()
                ),
            }
        };
        if mid != current_machine_id && archived.contains(&mid) {
            continue;
        }
        let entry = machines_map
            .entry(mid.clone())
            .or_insert_with(|| MachineRecord {
                machine_id: mid,
                machine_name: bundle.machine_name.clone(),
                os: bundle.source_os.clone(),
                last_seen_at: bundle.created_at,
                project_ids: std::collections::BTreeSet::new(),
            });
        entry.project_ids.insert(bundle.project_id.clone());
        if bundle.created_at > entry.last_seen_at {
            entry.last_seen_at = bundle.created_at;
        }
    }

    let local_ids: std::collections::BTreeSet<String> =
        projects.iter().map(|p| p.project_id.clone()).collect();
    let cur_entry = machines_map
        .entry(current_machine_id.clone())
        .or_insert_with(|| MachineRecord {
            machine_id: current_machine_id.clone(),
            machine_name: current_machine_name.clone(),
            os: current_os.as_str().to_string(),
            last_seen_at: SystemClock.now(),
            project_ids: std::collections::BTreeSet::new(),
        });
    cur_entry.machine_name = current_machine_name.clone();
    cur_entry.os = current_os.as_str().to_string();
    cur_entry.project_ids = local_ids.clone();

    let mut machines: Vec<MachineRecord> = machines_map.into_values().collect();
    machines.sort_by(|a, b| {
        let a_cur = a.machine_id == current_machine_id;
        let b_cur = b.machine_id == current_machine_id;
        b_cur.cmp(&a_cur).then_with(|| {
            a.machine_name
                .to_ascii_lowercase()
                .cmp(&b.machine_name.to_ascii_lowercase())
        })
    });

    let mut remote_bundles: Vec<BundleRecord> = manifest
        .bundles
        .into_values()
        .map(|mut b| {
            if is_bundle_from_current_machine(
                &b,
                &current_machine_id,
                &cfg,
                &os_hostname,
                current_os,
            ) {
                b.machine_id = Some(current_machine_id.clone());
                b.machine_name = current_machine_name.clone();
            }
            b
        })
        .collect();
    remote_bundles.sort_by(|a, b| {
        b.created_at
            .cmp(&a.created_at)
            .then_with(|| a.project_name.cmp(&b.project_name))
    });

    let _ = recover_orphaned_jobs(&effective);
    let upload_queue = load_upload_queue(&effective).unwrap_or_default();
    let dirty_project_ids = load_dirty_projects(&effective)
        .map(|d| d.projects.into_keys().collect())
        .unwrap_or_default();
    let active_uploads = has_active_uploads(&effective);

    Ok(ProjectsOverview {
        current_os,
        current_machine_id,
        current_machine_name,
        current_os_hostname: os_hostname,
        self_machine_ids,
        machines,
        projects,
        remote_bundles,
        upload_queue,
        dirty_project_ids,
        active_uploads,
        gofile_privacy_warning: GOFILE_PRIVACY_WARNING.to_string(),
    })
}

#[tauri::command]
pub async fn get_projects_overview() -> Result<ProjectsOverview, String> {
    run_blocking(build_projects_overview_sync).await
}

#[tauri::command]
pub async fn refresh_remote_transfers() -> Result<ProjectsOverview, String> {
    run_blocking(|| {
        let paths = AppPaths::detect().map_err(err_str)?;
        let mut cfg = load_config(&paths).map_err(err_str)?;
        let machine_id = ensure_persisted_machine_id(&paths, &mut cfg);
        let effective = paths.with_config_overrides(&cfg);

        let store = KeyringSecretStore::default();
        let token = resolve_active_token_or_recover(&store, cfg.auth.github_username.is_some());

        if let Some(remote_url) = cfg.git.remote_url.as_deref() {
            let git = GitEngine::new(&effective.vault_dir);
            if git
                .ensure_initialized(&cfg.git.branch, Some(remote_url))
                .is_ok()
            {
                let _ = git.pull_rebase(
                    &cfg.git.branch,
                    OsKind::current().as_str(),
                    &SystemClock,
                    token.as_deref(),
                );
            }
        }

        let overview = build_projects_overview_sync()?;
        if !cfg.paused && token.is_some() {
            let local_ids: std::collections::BTreeSet<String> =
                overview.projects.iter().map(|p| p.project_id.clone()).collect();
            let _ = record_local_machine_presence(
                &effective,
                &cfg,
                token.as_deref(),
                &machine_id,
                &local_ids,
            );
        }

        Ok(overview)
    })
    .await
}

#[tauri::command]
pub async fn enqueue_project_upload(
    app: AppHandle,
    project_id: String,
    preferred_provider: Option<BundleProviderKind>,
    gofile_consent_granted: bool,
) -> Result<UploadJob, String> {
    run_blocking(move || {
        let paths = AppPaths::detect().map_err(err_str)?;
        let cfg = load_config(&paths).map_err(err_str)?;
        let effective = paths.with_config_overrides(&cfg);
        let current_os = OsKind::current();
        let manifest = load_transfers_manifest(&effective).unwrap_or_default();
        let opts = ProjectDiscoveryOptions {
            current_os: Some(current_os.as_str().to_string()),
            extra_excludes: cfg.transfers.extra_bundle_excludes.clone(),
        };
        let projects =
            discover_projects(&effective, &cfg, Some(&manifest), &opts).map_err(err_str)?;

        let project = projects
            .into_iter()
            .find(|p| p.project_id == project_id || p.name.eq_ignore_ascii_case(&project_id))
            .ok_or_else(|| format!("Proyecto no encontrado localmente: {project_id}"))?;

        let job = core_enqueue_project_upload(
            &effective,
            &project,
            preferred_provider,
            gofile_consent_granted,
        )
        .map_err(err_str)?;

        if let Ok(q) = load_upload_queue(&effective) {
            let _ = app.emit("agysync:queue-update", &q);
        }
        ensure_in_process_upload_worker(&app);
        update_tray_with_tooltip(
            &app,
            TrayHealth::Syncing,
            &format!("agysync — Subiendo {}...", project.name),
        );
        Ok(job)
    })
    .await
}

#[tauri::command]
pub async fn enqueue_all_projects_upload(
    app: AppHandle,
    only_modified: bool,
) -> Result<Vec<UploadJob>, String> {
    run_blocking(move || {
        let paths = AppPaths::detect().map_err(err_str)?;
        let cfg = load_config(&paths).map_err(err_str)?;
        let effective = paths.with_config_overrides(&cfg);
        let current_os = OsKind::current();
        let manifest = load_transfers_manifest(&effective).unwrap_or_default();
        let opts = ProjectDiscoveryOptions {
            current_os: Some(current_os.as_str().to_string()),
            extra_excludes: cfg.transfers.extra_bundle_excludes.clone(),
        };
        let projects =
            discover_projects(&effective, &cfg, Some(&manifest), &opts).map_err(err_str)?;

        let targets: Vec<DiscoveredProject> = if only_modified {
            projects
                .into_iter()
                .filter(|p| p.has_local_changes)
                .collect()
        } else {
            projects
        };

        if targets.is_empty() {
            return Ok(Vec::new());
        }

        let mut jobs = Vec::with_capacity(targets.len());
        for proj in &targets {
            let job = core_enqueue_project_upload(&effective, proj, None, false).map_err(err_str)?;
            jobs.push(job);
        }

        if let Ok(q) = load_upload_queue(&effective) {
            let _ = app.emit("agysync:queue-update", &q);
        }
        ensure_in_process_upload_worker(&app);
        update_tray_with_tooltip(
            &app,
            TrayHealth::Syncing,
            &format!("agysync — Subiendo {} proyecto(s)...", jobs.len()),
        );
        Ok(jobs)
    })
    .await
}

#[tauri::command]
pub fn get_upload_queue_status() -> Result<UploadQueueFile, String> {
    let paths = AppPaths::detect().map_err(err_str)?;
    let cfg = load_config(&paths).map_err(err_str)?;
    let effective = paths.with_config_overrides(&cfg);
    load_upload_queue(&effective).map_err(err_str)
}

#[tauri::command]
pub async fn cancel_upload_job_cmd(app: AppHandle, job_id: String) -> Result<bool, String> {
    run_blocking(move || {
        let paths = AppPaths::detect().map_err(err_str)?;
        let cfg = load_config(&paths).map_err(err_str)?;
        let effective = paths.with_config_overrides(&cfg);
        let cancelled = cancel_upload_job(&effective, &job_id).map_err(err_str)?;
        if let Ok(q) = load_upload_queue(&effective) {
            let _ = app.emit("agysync:queue-update", &q);
        }
        Ok(cancelled)
    })
    .await
}

#[tauri::command]
pub async fn cancel_all_upload_jobs_cmd(app: AppHandle) -> Result<usize, String> {
    run_blocking(move || {
        let paths = AppPaths::detect().map_err(err_str)?;
        let cfg = load_config(&paths).map_err(err_str)?;
        let effective = paths.with_config_overrides(&cfg);
        let count = cancel_all_active_uploads(&effective).map_err(err_str)?;
        if let Ok(q) = load_upload_queue(&effective) {
            let _ = app.emit("agysync:queue-update", &q);
        }
        Ok(count)
    })
    .await
}

#[tauri::command]
pub async fn dismiss_upload_job_cmd(app: AppHandle, job_id: String) -> Result<bool, String> {
    run_blocking(move || {
        let paths = AppPaths::detect().map_err(err_str)?;
        let cfg = load_config(&paths).map_err(err_str)?;
        let effective = paths.with_config_overrides(&cfg);
        let dismissed = dismiss_upload_job(&effective, &job_id).map_err(err_str)?;
        if let Ok(q) = load_upload_queue(&effective) {
            let _ = app.emit("agysync:queue-update", &q);
        }
        Ok(dismissed)
    })
    .await
}

#[tauri::command]
pub async fn set_default_projects_dir(dir: String) -> Result<String, String> {
    run_blocking(move || {
        let trimmed = dir.trim();
        if trimmed.is_empty() {
            return Err("Debes elegir una carpeta válida.".to_string());
        }
        let paths = AppPaths::detect().map_err(err_str)?;
        let mut cfg = load_config(&paths).map_err(err_str)?;
        let target = PathBuf::from(trimmed);
        let _ = fs::create_dir_all(&target);
        if !target.join(".git").exists() {
            cfg.workspaces
                .retain(|w| !(w.local_path == target && w.project_id.is_none()));
        }
        cfg.default_projects_dir = Some(target);
        save_config(&paths, &cfg).map_err(err_str)?;
        Ok(trimmed.to_string())
    })
    .await
}

#[tauri::command]
pub async fn retry_upload_job_cmd(
    app: AppHandle,
    job_id: String,
    gofile_consent_granted: bool,
) -> Result<bool, String> {
    run_blocking(move || {
        let paths = AppPaths::detect().map_err(err_str)?;
        let cfg = load_config(&paths).map_err(err_str)?;
        let effective = paths.with_config_overrides(&cfg);

        let updated = if gofile_consent_granted {
            grant_gofile_consent_and_retry(&effective, &job_id).map_err(err_str)?
        } else {
            retry_upload_job(&effective, &job_id).map_err(err_str)?
        };

        if updated {
            if let Ok(q) = load_upload_queue(&effective) {
                let _ = app.emit("agysync:queue-update", &q);
            }
            ensure_in_process_upload_worker(&app);
            update_tray_with_tooltip(&app, TrayHealth::Syncing, "agysync — Reintentando subida...");
        }
        Ok(updated)
    })
    .await
}

#[tauri::command]
pub async fn download_and_restore_bundle(
    app: AppHandle,
    project_id: String,
    source_os: OsKind,
    dest_dir: String,
    force_overwrite: bool,
    create_backup: bool,
) -> Result<RestoreBundleResponse, String> {
    run_blocking(move || {
        let paths = AppPaths::detect().map_err(err_str)?;
        let mut cfg = load_config(&paths).map_err(err_str)?;
        let effective = paths.with_config_overrides(&cfg);
        let manifest = load_transfers_manifest(&effective).map_err(err_str)?;

        let key = BundleRecord::retention_key(&project_id, source_os.as_str());
        let bundle = manifest
            .bundles
            .get(&key)
            .cloned()
            .ok_or_else(|| {
                format!(
                    "No se encontró paquete remoto para '{project_id}' ({}).",
                    source_os.as_str()
                )
            })?;

        let dest_path = PathBuf::from(dest_dir.trim());
        if dest_dir.trim().is_empty() {
            return Err("Debes seleccionar una carpeta de destino válida.".to_string());
        }

        // Fast pre-check for newer local files BEFORE downloading gigabytes from remote!
        if !force_overwrite && dest_path.is_dir() {
            let newer = agysync_core::bundler::find_newer_local_files(&dest_path, bundle.created_at);
            if !newer.is_empty() {
                return Ok(RestoreBundleResponse::Outcome {
                    outcome: ExtractOutcome::NeedsConfirmation {
                        dest_dir: dest_path,
                        newer_files: newer,
                    },
                });
            }
        }

        update_tray_with_tooltip(
            &app,
            TrayHealth::Syncing,
            &format!("agysync — Descargando {}...", bundle.project_name),
        );

        let store = KeyringSecretStore::default();
        let token = resolve_active_token_or_recover(&store, cfg.auth.github_username.is_some());
        let gh_client = GitHubReleasesClient::new().map_err(err_str)?;
        let gofile_client = GofileClient::new().map_err(err_str)?;

        fs::create_dir_all(effective.staging_dir()).map_err(err_str)?;
        let dl_tmp = TempDir::new_in(effective.staging_dir()).map_err(err_str)?;

        let dl_res = download_bundle_to_dir(
            &cfg,
            &bundle,
            dl_tmp.path(),
            token.as_deref(),
            &gh_client,
            &gofile_client,
        );

        let parts = match dl_res {
            Ok(BundleDownloadResult::ReadyParts(p)) => p,
            Ok(BundleDownloadResult::NeedsBrowserFallback(
                GofileDownloadOutcome::ManualBrowserFallback {
                    download_page,
                    expected_filename,
                    reason,
                },
            )) => {
                update_tray_health(&app, TrayHealth::Synced);
                return Ok(RestoreBundleResponse::NeedsBrowserFallback {
                    download_page,
                    expected_filename,
                    reason,
                });
            }
            Ok(BundleDownloadResult::NeedsBrowserFallback(GofileDownloadOutcome::Downloaded(p))) => {
                vec![(p, bundle.parts.first().map(|pt| pt.sha256.clone()))]
            }
            Err(e) => {
                update_tray_health(&app, TrayHealth::ConflictOrError);
                return Err(e.to_string());
            }
        };

        let outcome = extract_and_link_project(
            &paths,
            &mut cfg,
            &bundle,
            parts,
            &dest_path,
            &ExtractOptions {
                force_overwrite,
                create_backup,
                target_os: Some(OsKind::current()),
            },
        )
        .map_err(|e| {
            update_tray_health(&app, TrayHealth::ConflictOrError);
            e.to_string()
        })?;

        if matches!(outcome, ExtractOutcome::Extracted { .. }) && !cfg.paused && token.is_some() {
            let machine_id = ensure_persisted_machine_id(&paths, &mut cfg);
            let effective_after = paths.with_config_overrides(&cfg);
            let manifest_after = load_transfers_manifest(&effective_after).unwrap_or_default();
            let opts = ProjectDiscoveryOptions {
                current_os: Some(OsKind::current().as_str().to_string()),
                extra_excludes: cfg.transfers.extra_bundle_excludes.clone(),
            };
            if let Ok(projects) =
                discover_projects(&effective_after, &cfg, Some(&manifest_after), &opts)
            {
                let local_ids: std::collections::BTreeSet<String> =
                    projects.into_iter().map(|p| p.project_id).collect();
                let _ = record_local_machine_presence(
                    &effective_after,
                    &cfg,
                    token.as_deref(),
                    &machine_id,
                    &local_ids,
                );
            }
        }

        update_tray_health(&app, TrayHealth::Synced);
        let _ = app.emit("agysync:refresh", ());
        Ok(RestoreBundleResponse::Outcome { outcome })
    })
    .await
}

#[tauri::command]
pub async fn restore_bundle_from_local_file(
    app: AppHandle,
    project_id: String,
    source_os: OsKind,
    local_archive_path: String,
    dest_dir: String,
    force_overwrite: bool,
    create_backup: bool,
) -> Result<ExtractOutcome, String> {
    run_blocking(move || {
        let paths = AppPaths::detect().map_err(err_str)?;
        let mut cfg = load_config(&paths).map_err(err_str)?;
        let effective = paths.with_config_overrides(&cfg);
        let manifest = load_transfers_manifest(&effective).map_err(err_str)?;

        let key = BundleRecord::retention_key(&project_id, source_os.as_str());
        let bundle = manifest
            .bundles
            .get(&key)
            .cloned()
            .ok_or_else(|| format!("Paquete remoto no encontrado: {project_id}"))?;

        let archive_path = PathBuf::from(local_archive_path.trim());
        if !archive_path.is_file() {
            return Err(format!("Archivo no encontrado: {}", archive_path.display()));
        }

        let expected_sha = bundle.parts.first().map(|p| p.sha256.clone());
        let outcome = extract_and_link_project(
            &paths,
            &mut cfg,
            &bundle,
            vec![(archive_path, expected_sha)],
            &PathBuf::from(dest_dir.trim()),
            &ExtractOptions {
                force_overwrite,
                create_backup,
                target_os: Some(OsKind::current()),
            },
        )
        .map_err(err_str)?;

        let _ = app.emit("agysync:refresh", ());
        Ok(outcome)
    })
    .await
}

#[tauri::command]
pub async fn set_auto_exit_after_uploads(enabled: bool) -> Result<bool, String> {
    run_blocking(move || {
        let paths = AppPaths::detect().map_err(err_str)?;
        let mut cfg = load_config(&paths).map_err(err_str)?;
        cfg.transfers.auto_exit_after_uploads = enabled;
        save_config(&paths, &cfg).map_err(err_str)?;
        Ok(enabled)
    })
    .await
}

#[tauri::command]
pub async fn open_local_folder(path: String) -> Result<(), String> {
    run_blocking(move || {
        let trimmed = path.trim();
        if trimmed.is_empty() {
            return Err("La ruta del proyecto está vacía.".to_string());
        }
        let candidate = PathBuf::from(trimmed);
        let target = if candidate.is_dir() {
            candidate
        } else if let Some(parent) = candidate.parent().filter(|p| p.is_dir()) {
            parent.to_path_buf()
        } else {
            return Err(format!("La carpeta no existe: {trimmed}"));
        };

        #[cfg(target_os = "windows")]
        {
            Command::new("explorer")
                .arg(&target)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| format!("No se pudo abrir el explorador: {e}"))?;
        }

        #[cfg(target_os = "macos")]
        {
            Command::new("open")
                .arg(&target)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| format!("No se pudo abrir Finder: {e}"))?;
        }

        #[cfg(all(unix, not(target_os = "macos")))]
        {
            Command::new("xdg-open")
                .arg(&target)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| format!("No se pudo abrir el gestor de archivos: {e}"))?;
        }

        Ok(())
    })
    .await
}

#[tauri::command]
pub async fn remap_project_location(
    app: AppHandle,
    project_id: String,
    project_name: String,
    new_path: String,
) -> Result<ProjectsOverview, String> {
    run_blocking(move || {
        let trimmed = new_path.trim();
        if trimmed.is_empty() {
            return Err("Debes seleccionar una carpeta válida.".to_string());
        }
        let target = PathBuf::from(trimmed);
        if !target.is_dir() {
            return Err(format!("La carpeta seleccionada no existe: {trimmed}"));
        }

        let paths = AppPaths::detect().map_err(err_str)?;
        let mut cfg = load_config(&paths).map_err(err_str)?;
        let effective = paths.with_config_overrides(&cfg);

        upsert_project_workspace_mapping(&mut cfg, &project_id, &project_name, &target);
        save_config(&paths, &cfg).map_err(err_str)?;
        let _ = rewrite_antigravity_memory_paths(&effective, &cfg, OsKind::current());
        let _ = app.emit("agysync:refresh", ());

        build_projects_overview_sync()
    })
    .await
}

// ============================================================================
// First-Run Onboarding Wizard Commands (Zero-Friction GitHub Login & Setup)
// ============================================================================

#[tauri::command]
pub fn start_onboarding_github_login(
    app: AppHandle,
    force_browser_prompt: Option<bool>,
) -> Result<OnboardingAuthStart, String> {
    let paths = AppPaths::detect().map_err(err_str)?;
    let cfg = load_config(&paths).map_err(err_str)?;
    let client = GitHubAuthClient::new().map_err(err_str)?;
    let force_fresh = force_browser_prompt.unwrap_or(false);

    // Cancel any previous in-flight browser login cleanly.
    if let Ok(mut guard) = oauth_cancel_slot().lock() {
        if let Some(prev) = guard.take() {
            prev.store(true, Ordering::SeqCst);
        }
    }

    // 1. If the build has an embedded GitHub OAuth App Client ID:
    if let Ok(client_id) = resolve_github_client_id(&cfg.auth) {
        log_diagnostic(
            "INFO",
            &format!("Onboarding auth: using configured GitHub client_id (force_fresh={force_fresh})"),
        );
        if supports_automatic_browser_oauth(&cfg.auth) {
            let port = resolve_oauth_callback_port();
            let server = LoopbackOAuthServer::bind(port).map_err(err_str)?;
            let redirect_uri = server.redirect_uri();
            let pkce = PkceParameters::generate();
            let authorize_url = client.build_authorize_url(&client_id, &redirect_uri, &pkce);

            let cancel = Arc::new(AtomicBool::new(false));
            if let Ok(mut guard) = oauth_cancel_slot().lock() {
                *guard = Some(Arc::clone(&cancel));
            }

            let client_secret = resolve_github_client_secret();
            let exchange_url = resolve_oauth_exchange_url();
            let expected_state = pkce.state.clone();
            let code_verifier = pkce.code_verifier.clone();
            let handle = app.clone();

            std::thread::spawn(move || {
                let outcome: Result<String, (bool, String)> = (|| {
                    let code = server
                        .wait_for_callback(&expected_state, &cancel, Duration::from_secs(300))
                        .map_err(|e| (cancel.load(Ordering::SeqCst), e.to_string()))?;

                    let token = client
                        .exchange_browser_code(
                            &client_id,
                            client_secret.as_deref(),
                            exchange_url.as_deref(),
                            &code,
                            &redirect_uri,
                            &code_verifier,
                        )
                        .map_err(|e| (false, e.to_string()))?;

                    let paths = AppPaths::detect().map_err(|e| (false, e.to_string()))?;
                    let mut cfg = load_config(&paths).map_err(|e| (false, e.to_string()))?;
                    let store = KeyringSecretStore::default();
                    let user = store_authorized_user(&paths, &mut cfg, &client, &store, &token)
                        .map_err(|e| (false, e.to_string()))?;
                    Ok(user.login)
                })();

                clear_cancel_if_matching(&cancel);
                emit_onboarding_auth_event(&handle, outcome);
            });

            return Ok(OnboardingAuthStart::BrowserLoopback { authorize_url });
        }

        // Clean fallback when only Client ID is embedded (no secret/proxy): Device Flow
        let resp = client.start_device_flow(&client_id).map_err(|e| {
            let msg = err_str(e);
            log_diagnostic("ERROR", &format!("Device flow start failed (configured client_id): {msg}"));
            msg
        })?;
        return Ok(OnboardingAuthStart::DeviceFlow {
            authorize_url: resp.verification_uri,
            user_code: resp.user_code,
            device_code: resp.device_code,
            interval: resp.interval,
        });
    }

    // 2. Zero-config login via system GitHub authenticators (GitHub CLI / Git Credential Manager)
    //    when available on this OS (standard on Windows/macOS).
    if has_system_github_helper(&client, force_fresh) {
        log_diagnostic(
            "INFO",
            &format!("Onboarding auth: using SystemBrowserHelper (force_fresh={force_fresh})"),
        );
        let cancel = Arc::new(AtomicBool::new(false));
        if let Ok(mut guard) = oauth_cancel_slot().lock() {
            *guard = Some(Arc::clone(&cancel));
        }
        let handle = app.clone();

        std::thread::spawn(move || {
            let outcome = authenticate_via_system_github(&client, &cancel, force_fresh);
            clear_cancel_if_matching(&cancel);
            emit_onboarding_auth_event(&handle, outcome);
        });

        return Ok(OnboardingAuthStart::SystemBrowserHelper);
    }

    // 3. Cross-platform fallback (e.g. Linux/CachyOS where `git` does not bundle GCM):
    //    GitHub Device Flow opens the browser directly with zero external dependencies.
    log_diagnostic(
        "INFO",
        "Onboarding auth: no system helper detected; starting GitHub Device Flow fallback",
    );
    let resp = client
        .start_device_flow(FALLBACK_PUBLIC_GITHUB_CLIENT_ID)
        .map_err(|e| {
            let msg = err_str(e);
            log_diagnostic("ERROR", &format!("Fallback Device Flow start failed: {msg}"));
            msg
        })?;
    log_diagnostic(
        "INFO",
        &format!(
            "Device Flow started cleanly (verification_uri={}, interval={}s)",
            resp.verification_uri, resp.interval
        ),
    );
    Ok(OnboardingAuthStart::DeviceFlow {
        authorize_url: resp.verification_uri,
        user_code: resp.user_code,
        device_code: resp.device_code,
        interval: resp.interval,
    })
}

fn has_system_github_helper(client: &GitHubAuthClient, force_fresh: bool) -> bool {
    if !force_fresh {
        if let Some(tok) = try_gh_cli_token() {
            if client.get_authenticated_user(&tok).is_ok() {
                log_diagnostic("INFO", "Detected valid active `gh auth token` session");
                return true;
            }
            log_diagnostic("WARN", "Ignoring `gh auth token`: GitHub API validation failed");
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let gcm = has_git_credential_manager();
        log_diagnostic("INFO", &format!("git credential-manager available: {gcm}"));
        gcm
    }
    #[cfg(target_os = "linux")]
    {
        log_diagnostic(
            "INFO",
            "Skipping `git-credential-manager` check on Linux; using direct Device Flow browser auth",
        );
        false
    }
}

#[cfg(not(target_os = "linux"))]
fn has_git_credential_manager() -> bool {
    let mut cmd = Command::new("git");
    cmd.args(["credential-manager", "--version"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(target_os = "windows")]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd.status().map(|s| s.success()).unwrap_or(false)
}

fn clear_cancel_if_matching(cancel: &Arc<AtomicBool>) {
    if let Ok(mut guard) = oauth_cancel_slot().lock() {
        if let Some(active) = guard.as_ref() {
            if Arc::ptr_eq(active, cancel) {
                *guard = None;
            }
        }
    }
}

fn emit_onboarding_auth_event(app: &AppHandle, outcome: Result<String, (bool, String)>) {
    let evt = match outcome {
        Ok(username) => OnboardingAuthEvent {
            ok: true,
            username: Some(username),
            canceled: false,
            error: None,
        },
        Err((canceled, msg)) => OnboardingAuthEvent {
            ok: false,
            username: None,
            canceled,
            error: if canceled { None } else { Some(msg) },
        },
    };
    let _ = app.emit("agysync:onboarding-auth", evt);
}

fn authenticate_via_system_github(
    client: &GitHubAuthClient,
    cancel: &AtomicBool,
    force_fresh: bool,
) -> Result<String, (bool, String)> {
    // A. If user did not explicitly request switching accounts, reuse active GitHub CLI session immediately.
    if !force_fresh {
        if let Some(token) = try_gh_cli_token() {
            if let Ok(username) = persist_verified_token(client, &token) {
                return Ok(username);
            }
        }
    }

    if cancel.load(Ordering::SeqCst) {
        return Err((true, "Inicio de sesión cancelado.".to_string()));
    }

    // B. Use official Git Credential Manager (bundled with Git on Windows/macOS/Linux),
    // which opens the native GitHub browser login automatically if no session is stored.
    if force_fresh {
        let _ = erase_gcm_github_credential();
    }

    if let Some(token) = try_git_credential_manager_token(cancel, force_fresh)? {
        let username = persist_verified_token(client, &token).map_err(|e| (false, e))?;
        return Ok(username);
    }

    Err((
        false,
        "No pudimos abrir el inicio de sesión de GitHub automáticamente en este equipo. Comprueba que Git esté instalado e inténtalo de nuevo."
            .to_string(),
    ))
}

fn persist_verified_token(client: &GitHubAuthClient, token: &str) -> Result<String, String> {
    let paths = AppPaths::detect().map_err(err_str)?;
    let mut cfg = load_config(&paths).map_err(err_str)?;
    let store = KeyringSecretStore::default();
    let user = store_authorized_user(&paths, &mut cfg, client, &store, token).map_err(|e| {
        let msg = err_str(e);
        log_diagnostic("ERROR", &format!("Failed to persist verified GitHub token: {msg}"));
        msg
    })?;
    log_diagnostic("INFO", &format!("GitHub account authorized and stored: @{}", user.login));
    Ok(user.login)
}

fn try_gh_cli_token() -> Option<String> {
    let mut cmd = Command::new("gh");
    cmd.args(["auth", "token"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(target_os = "windows")]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    let tok = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if tok.is_empty() {
        None
    } else {
        Some(tok)
    }
}

fn erase_gcm_github_credential() -> Result<(), String> {
    let mut cmd = Command::new("git");
    cmd.args(["credential-manager", "erase"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(target_os = "windows")]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd.spawn().map_err(err_str)?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(b"protocol=https\nhost=github.com\n\n");
    }
    let _ = child.wait();
    Ok(())
}

fn try_git_credential_manager_token(
    cancel: &AtomicBool,
    force_interactive: bool,
) -> Result<Option<String>, (bool, String)> {
    let mut cmd = Command::new("git");
    cmd.args(["credential-manager", "get"])
        .env("GCM_PROVIDER", "github")
        .env(
            "GCM_INTERACTIVE",
            if force_interactive { "always" } else { "auto" },
        )
        .env("GCM_GUI_PROMPT", "true")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(target_os = "windows")]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(_) => return Ok(None),
    };

    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(b"protocol=https\nhost=github.com\n\n");
    }

    let deadline = std::time::Instant::now() + Duration::from_secs(300);
    loop {
        if cancel.load(Ordering::SeqCst) {
            let _ = child.kill();
            let _ = child.wait();
            return Err((true, "Inicio de sesión cancelado.".to_string()));
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err((
                false,
                "Se agotó el tiempo de espera para completar el inicio de sesión en el navegador."
                    .to_string(),
            ));
        }
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => std::thread::sleep(Duration::from_millis(80)),
            Err(e) => return Err((false, e.to_string())),
        }
    }

    let output = child.wait_with_output().map_err(|e| (false, e.to_string()))?;
    if !output.status.success() {
        let stderr_txt = String::from_utf8_lossy(&output.stderr);
        log_diagnostic(
            "WARN",
            &format!(
                "git credential-manager get failed (status={:?}): {}",
                output.status.code(),
                stderr_txt.trim()
            ),
        );
        return Ok(None);
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    for line in stdout.lines() {
        if let Some(pwd) = line.strip_prefix("password=") {
            let trimmed = pwd.trim();
            if !trimmed.is_empty() {
                return Ok(Some(trimmed.to_string()));
            }
        }
    }
    Ok(None)
}

#[tauri::command]
pub fn cancel_onboarding_github_login() -> Result<(), String> {
    if let Ok(mut guard) = oauth_cancel_slot().lock() {
        if let Some(active) = guard.take() {
            active.store(true, Ordering::SeqCst);
        }
    }
    Ok(())
}

#[tauri::command]
pub fn poll_onboarding_device_auth(device_code: String) -> Result<OnboardingDevicePoll, String> {
    let paths = AppPaths::detect().map_err(err_str)?;
    let mut cfg = load_config(&paths).map_err(err_str)?;
    let client_id = resolve_github_client_id(&cfg.auth)
        .unwrap_or_else(|_| FALLBACK_PUBLIC_GITHUB_CLIENT_ID.to_string());
    let client = GitHubAuthClient::new().map_err(err_str)?;

    match client
        .poll_device_token_once(&client_id, &device_code)
        .map_err(|e| {
            let msg = err_str(e);
            log_diagnostic("ERROR", &format!("Device Flow poll HTTP error: {msg}"));
            msg
        })?
    {
        DevicePollResult::Authorized { access_token, .. } => {
            let store = KeyringSecretStore::default();
            let user = store_authorized_user(&paths, &mut cfg, &client, &store, &access_token)
                .map_err(|e| {
                    let msg = err_str(e);
                    log_diagnostic(
                        "ERROR",
                        &format!("Device Flow authorized but failed saving token/user: {msg}"),
                    );
                    msg
                })?;
            log_diagnostic(
                "INFO",
                &format!("Device Flow login completed cleanly as @{}", user.login),
            );
            Ok(OnboardingDevicePoll {
                status: "authorized".to_string(),
                username: Some(user.login),
                interval_secs: None,
            })
        }
        DevicePollResult::AuthorizationPending => Ok(OnboardingDevicePoll {
            status: "pending".to_string(),
            username: None,
            interval_secs: None,
        }),
        DevicePollResult::SlowDown { interval_secs } => Ok(OnboardingDevicePoll {
            status: "slow_down".to_string(),
            username: None,
            interval_secs: Some(interval_secs),
        }),
        DevicePollResult::Expired => Ok(OnboardingDevicePoll {
            status: "expired".to_string(),
            username: None,
            interval_secs: None,
        }),
        DevicePollResult::AccessDenied => Ok(OnboardingDevicePoll {
            status: "access_denied".to_string(),
            username: None,
            interval_secs: None,
        }),
    }
}

#[tauri::command]
pub fn onboarding_check_antigravity(
    custom_gemini_dir: Option<String>,
) -> Result<OnboardingAntigravityCheck, String> {
    let paths = AppPaths::detect().map_err(err_str)?;
    let mut cfg = load_config(&paths).map_err(err_str)?;

    if let Some(raw) = custom_gemini_dir {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let mut chosen = PathBuf::from(trimmed);
            // If the user picked the inner `antigravity` directory directly, normalize to its parent `.gemini`.
            if chosen
                .file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.eq_ignore_ascii_case("antigravity"))
                .unwrap_or(false)
            {
                if let Some(parent) = chosen.parent() {
                    chosen = parent.to_path_buf();
                }
            }
            cfg.gemini_dir_override = Some(chosen);
            save_config(&paths, &cfg).map_err(err_str)?;
        }
    }

    let effective = paths.with_config_overrides(&cfg);
    let detected = effective.antigravity_dir.is_dir();
    Ok(OnboardingAntigravityCheck {
        detected,
        path: effective.antigravity_dir.to_string_lossy().to_string(),
    })
}

#[tauri::command]
pub async fn onboarding_setup_github_storage(app: AppHandle) -> Result<EnsureRepoResult, String> {
    run_blocking(move || {
        let paths = AppPaths::detect().map_err(err_str)?;
        let mut cfg = load_config(&paths).map_err(err_str)?;
        let store = KeyringSecretStore::default();
        let token = resolve_active_token_or_recover(&store, cfg.auth.github_username.is_some())
            .ok_or_else(|| {
                "No se encontró una sesión activa de GitHub. Vuelve al paso anterior e inicia sesión."
                    .to_string()
            })?;
        let client = GitHubAuthClient::new().map_err(err_str)?;
        let repo = provision_github_vault(&paths, &mut cfg, &client, &token).map_err(err_str)?;
        update_tray_health(&app, TrayHealth::Synced);
        Ok(repo)
    })
    .await
}

#[tauri::command]
pub async fn onboarding_activate_integration() -> Result<OnboardingIntegrationResult, String> {
    run_blocking(|| {
        let paths = AppPaths::detect().map_err(err_str)?;
        let cfg = load_config(&paths).map_err(err_str)?;
        let effective = paths.with_config_overrides(&cfg);
        let cli_bin = resolve_cli_binary_path();
        install_hooks(&effective, &cli_bin).map_err(err_str)?;
        install_skill(&effective, &cli_bin).map_err(err_str)?;
        Ok(OnboardingIntegrationResult {
            hooks_installed: true,
            skill_installed: true,
        })
    })
    .await
}

#[tauri::command]
pub async fn set_permanent_machine_name(machine_name: String) -> Result<String, String> {
    run_blocking(move || {
        let trimmed = machine_name.trim();
        if trimmed.is_empty() {
            return Err("El nombre del equipo no puede estar vacío.".to_string());
        }
        let cleaned: String = trimmed.chars().take(40).collect();
        let paths = AppPaths::detect().map_err(err_str)?;
        let mut cfg = load_config(&paths).map_err(err_str)?;
        // Permanent once explicitly chosen, unless empty/unset previously.
        if cfg
            .machine_name
            .as_deref()
            .map(str::trim)
            .is_some_and(|s| !s.is_empty())
        {
            return Ok(cfg.machine_name.clone().unwrap_or(cleaned));
        }
        let machine_id = ensure_persisted_machine_id(&paths, &mut cfg);
        cfg.machine_name = Some(cleaned.clone());
        save_config(&paths, &cfg).map_err(err_str)?;

        let effective = paths.with_config_overrides(&cfg);
        let store = KeyringSecretStore::default();
        let token = resolve_active_token_or_recover(&store, cfg.auth.github_username.is_some());
        if let Ok(ov) = build_projects_overview_sync() {
            let local_ids: std::collections::BTreeSet<String> =
                ov.projects.iter().map(|p| p.project_id.clone()).collect();
            let _ = record_local_machine_presence(
                &effective,
                &cfg,
                token.as_deref(),
                &machine_id,
                &local_ids,
            );
        }
        Ok(cleaned)
    })
    .await
}

#[tauri::command]
pub async fn resolve_project_github_url(git_remote: String) -> Result<ResolvedGitHubLink, String> {
    run_blocking(move || {
        let trimmed = git_remote.trim();
        if !is_github_remote_url(trimmed) {
            return Err("El proyecto no está vinculado a un repositorio de GitHub.".to_string());
        }
        let (owner, repo) = parse_github_owner_repo(trimmed).map_err(err_str)?;
        let paths = AppPaths::detect().map_err(err_str)?;
        let cfg = load_config(&paths).map_err(err_str)?;
        let store = KeyringSecretStore::default();
        let token = resolve_active_token_or_recover(&store, cfg.auth.github_username.is_some());
        let client = GitHubReleasesClient::new().map_err(err_str)?;
        Ok(client.resolve_project_web_url(&owner, &repo, token.as_deref()))
    })
    .await
}

#[tauri::command]
pub async fn archive_machine(
    app: AppHandle,
    machine_id: String,
) -> Result<ProjectsOverview, String> {
    run_blocking(move || {
        let paths = AppPaths::detect().map_err(err_str)?;
        let mut cfg = load_config(&paths).map_err(err_str)?;
        let current_id = ensure_persisted_machine_id(&paths, &mut cfg);
        let trimmed = machine_id.trim();
        if trimmed.is_empty() {
            return Err("Identificador de equipo inválido.".to_string());
        }
        if trimmed == current_id {
            return Err("No puedes retirar el equipo actual.".to_string());
        }
        let store = KeyringSecretStore::default();
        let token = resolve_active_token_or_recover(&store, cfg.auth.github_username.is_some());
        archive_machine_in_manifest(&paths, &cfg, token.as_deref(), trimmed).map_err(err_str)?;
        let _ = app.emit("agysync:refresh", ());
        build_projects_overview_sync()
    })
    .await
}

#[tauri::command]
pub async fn complete_onboarding(
    app: AppHandle,
    default_projects_dir: String,
    machine_name: Option<String>,
) -> Result<DashboardSnapshot, String> {
    run_blocking(move || {
        let paths = AppPaths::detect().map_err(err_str)?;
        let mut cfg = load_config(&paths).map_err(err_str)?;
        let machine_id = ensure_persisted_machine_id(&paths, &mut cfg);
        if let Some(raw_name) = machine_name {
            let trimmed = raw_name.trim();
            if !trimmed.is_empty()
                && cfg
                    .machine_name
                    .as_deref()
                    .map(str::trim)
                    .is_none_or(|s| s.is_empty())
            {
                cfg.machine_name = Some(trimmed.chars().take(40).collect());
            }
        }
        let trimmed = default_projects_dir.trim();
        if !trimmed.is_empty() {
            let dir = PathBuf::from(trimmed);
            let _ = fs::create_dir_all(&dir);
            // Keep `default_projects_dir` as a container folder (sub-projects are auto-discovered),
            // rather than registering the entire container folder as a single project workspace.
            if !dir.join(".git").exists() {
                cfg.workspaces
                    .retain(|w| !(w.local_path == dir && w.project_id.is_none()));
            }
            cfg.default_projects_dir = Some(dir);
        }

        cfg.onboarding_completed = true;
        save_config(&paths, &cfg).map_err(err_str)?;

        // Register this computer in `transfers.json` right away so other machines see it.
        let effective = paths.with_config_overrides(&cfg);
        let store = KeyringSecretStore::default();
        let token = resolve_active_token_or_recover(&store, cfg.auth.github_username.is_some());
        if token.is_some() {
            if let Ok(ov) = build_projects_overview_sync() {
                let local_ids: std::collections::BTreeSet<String> =
                    ov.projects.iter().map(|p| p.project_id.clone()).collect();
                let _ = record_local_machine_presence(
                    &effective,
                    &cfg,
                    token.as_deref(),
                    &machine_id,
                    &local_ids,
                );
            }
        }

        update_tray_health(&app, TrayHealth::Synced);
        let _ = app.emit("agysync:refresh", ());
        build_dashboard_snapshot_sync()
    })
    .await
}
