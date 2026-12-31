use crate::config::{
    atomic_write_str, effective_machine_name, ensure_persisted_machine_id, load_config, AppPaths,
};
#[cfg(target_os = "windows")]
use crate::config::CREATE_NO_WINDOW;
use crate::error::{AgySyncError, Result};
use crate::logging::append_log;
use crate::models::{
    BundleProviderKind, DirtyProjectEntry, DirtyProjectsFile, DiscoveredProject, OsKind,
    SyncConfig, UploadJob, UploadJobStatus, UploadQueueFile,
};
use crate::projects::discovery::{inspect_project_dir, ProjectDiscoveryOptions};
use crate::providers::{
    cleanup_previous_same_os_bundle, commit_and_push_bundle_records_batch, load_transfers_manifest,
    upload_project_bundle_stage, GitHubReleasesClient, GofileClient, PublishRequest, StagedUpload,
};
use crate::vault_sync::{Clock, SystemClock};
use chrono::Utc;
use fs2::FileExt;
use serde::Deserialize;
use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use uuid::Uuid;

static CANCELED_JOB_IDS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
static QUEUE_FILE_MUTEX: OnceLock<Mutex<()>> = OnceLock::new();

fn queue_file_lock() -> &'static Mutex<()> {
    QUEUE_FILE_MUTEX.get_or_init(|| Mutex::new(()))
}

fn canceled_jobs_set() -> &'static Mutex<HashSet<String>> {
    CANCELED_JOB_IDS.get_or_init(|| Mutex::new(HashSet::new()))
}

fn mark_job_canceled_in_memory(job_id: &str) {
    if let Ok(mut set) = canceled_jobs_set().lock() {
        set.insert(job_id.to_string());
    }
}

fn clear_job_canceled_in_memory(job_id: &str) {
    if let Ok(mut set) = canceled_jobs_set().lock() {
        set.remove(job_id);
    }
}

fn is_job_canceled(paths: &AppPaths, job_id: &str) -> bool {
    if let Ok(set) = canceled_jobs_set().lock() {
        if set.contains(job_id) {
            return true;
        }
    }
    load_upload_queue(paths)
        .ok()
        .and_then(|q| q.jobs.into_iter().find(|j| j.job_id == job_id))
        .map(|j| j.status == UploadJobStatus::Canceled)
        .unwrap_or(false)
}

#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;

#[cfg(target_os = "windows")]
const DETACHED_WORKER_FLAGS: u32 = 0x0000_0008 | 0x0000_0200 | CREATE_NO_WINDOW;

fn with_queue_file_lock<T, F>(paths: &AppPaths, f: F) -> Result<T>
where
    F: FnOnce() -> Result<T>,
{
    let _in_proc = queue_file_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    paths.ensure_agysync_dir()?;
    let lock_name = match paths.session {
        crate::models::AppSessionKind::Antigravity => "upload_queue.lock",
        crate::models::AppSessionKind::OpenCode => "opencode_upload_queue.lock",
    };
    let lock_path = paths.agysync_dir.join(lock_name);
    let lock_file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|e| AgySyncError::io_path(&lock_path, e))?;
    lock_file
        .lock_exclusive()
        .map_err(|e| AgySyncError::io_path(&lock_path, e))?;
    let res = f();
    let _ = lock_file.unlock();
    res
}

fn with_dirty_file_lock<T, F>(paths: &AppPaths, f: F) -> Result<T>
where
    F: FnOnce() -> Result<T>,
{
    paths.ensure_agysync_dir()?;
    let lock_name = match paths.session {
        crate::models::AppSessionKind::Antigravity => "dirty_projects.lock",
        crate::models::AppSessionKind::OpenCode => "opencode_dirty_projects.lock",
    };
    let lock_path = paths.agysync_dir.join(lock_name);
    let lock_file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|e| AgySyncError::io_path(&lock_path, e))?;
    lock_file
        .lock_exclusive()
        .map_err(|e| AgySyncError::io_path(&lock_path, e))?;
    let res = f();
    let _ = lock_file.unlock();
    res
}

/// Optional endpoint overrides (used in tests or custom enterprise setups).
#[derive(Debug, Clone, Default)]
pub struct WorkerEndpoints {
    pub github_api_base: Option<String>,
    pub github_upload_base: Option<String>,
    pub gofile_api_base: Option<String>,
    pub gofile_upload_url: Option<String>,
    pub allow_local_only_vault: bool,
}

impl WorkerEndpoints {
    /// Read optional testing overrides from environment variables (`AGYSYNC_TEST_*`).
    /// Disabled in release builds so untrusted env vars cannot redirect GitHub bearer tokens.
    pub fn from_env() -> Self {
        #[cfg(any(test, debug_assertions))]
        {
            Self {
                github_api_base: std::env::var("AGYSYNC_TEST_GITHUB_API")
                    .ok()
                    .filter(|s| !s.is_empty()),
                github_upload_base: std::env::var("AGYSYNC_TEST_GITHUB_UPLOAD")
                    .ok()
                    .filter(|s| !s.is_empty()),
                gofile_api_base: std::env::var("AGYSYNC_TEST_GOFILE_API")
                    .ok()
                    .filter(|s| !s.is_empty()),
                gofile_upload_url: std::env::var("AGYSYNC_TEST_GOFILE_UPLOAD")
                    .ok()
                    .filter(|s| !s.is_empty()),
                allow_local_only_vault: std::env::var("AGYSYNC_TEST_LOCAL_ONLY_VAULT")
                    .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
                    .unwrap_or(false),
            }
        }
        #[cfg(not(any(test, debug_assertions)))]
        {
            Self::default()
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QueueProcessSummary {
    pub processed: usize,
    pub succeeded: usize,
    pub awaiting_consent: usize,
    pub failed: usize,
}

pub fn load_dirty_projects(paths: &AppPaths) -> Result<DirtyProjectsFile> {
    let f = paths.dirty_projects_file();
    if !f.is_file() {
        return Ok(DirtyProjectsFile {
            schema_version: 1,
            ..Default::default()
        });
    }
    let raw = fs::read_to_string(&f).map_err(|e| AgySyncError::io_path(&f, e))?;
    let clean = raw.trim_start_matches('\u{FEFF}').trim();
    if clean.is_empty() {
        return Ok(DirtyProjectsFile {
            schema_version: 1,
            ..Default::default()
        });
    }
    Ok(serde_json::from_str(clean)?)
}

pub fn save_dirty_projects(paths: &AppPaths, dirty: &DirtyProjectsFile) -> Result<()> {
    let serialized = serde_json::to_string_pretty(dirty)?;
    atomic_write_str(&paths.dirty_projects_file(), &format!("{serialized}\n"))
}

/// Record a modified local project directory in `~/.agysync/dirty_projects.json`.
pub fn mark_project_dirty(
    paths: &AppPaths,
    config: &SyncConfig,
    project_dir: &Path,
) -> Result<Option<DirtyProjectEntry>> {
    if !project_dir.is_dir() {
        return Ok(None);
    }
    let effective = paths.with_config_overrides(config);
    if project_dir == effective.home_dir
        || project_dir.starts_with(&effective.gemini_dir)
        || project_dir.starts_with(&effective.agysync_dir)
        || project_dir.starts_with(&effective.opencode_config_dir)
        || project_dir.starts_with(&effective.opencode_data_dir)
    {
        return Ok(None);
    }

    let ws_match = config.workspaces.iter().find(|w| {
        if cfg!(target_os = "windows") {
            w.local_path
                .to_string_lossy()
                .eq_ignore_ascii_case(&project_dir.to_string_lossy())
        } else {
            w.local_path == project_dir
        }
    });

    let project = inspect_project_dir(
        project_dir,
        ws_match,
        None,
        OsKind::current().as_str(),
        &config.transfers.extra_bundle_excludes,
    )?;

    let entry = DirtyProjectEntry {
        project_id: project.project_id.clone(),
        project_name: project.name,
        local_path: project.local_path,
        marked_at: Utc::now(),
    };
    with_dirty_file_lock(&effective, || {
        let mut dirty = load_dirty_projects(&effective)?;
        dirty.schema_version = 1;
        dirty.projects.insert(project.project_id, entry.clone());
        save_dirty_projects(&effective, &dirty)
    })?;
    Ok(Some(entry))
}

/// Parse Antigravity's `Stop` hook JSON payload from stdin and mark active workspace(s) dirty.
/// Returns `(marked_count, fully_idle)`.
pub fn mark_projects_dirty_from_hook_stdin(
    paths: &AppPaths,
    config: &SyncConfig,
    stdin_json: &str,
) -> Result<(usize, bool)> {
    #[derive(Deserialize, Default)]
    #[serde(rename_all = "camelCase")]
    struct StopHookInput {
        #[serde(default)]
        workspace_paths: Vec<PathBuf>,
        #[serde(default)]
        cwd: Option<PathBuf>,
        #[serde(default)]
        fully_idle: Option<bool>,
    }

    let parsed: StopHookInput = if stdin_json.trim().is_empty() {
        StopHookInput::default()
    } else {
        serde_json::from_str(stdin_json).unwrap_or_default()
    };

    let mut dirs = parsed.workspace_paths;
    if dirs.is_empty() {
        if let Some(cwd) = parsed.cwd {
            dirs.push(cwd);
        }
    }

    let mut count = 0usize;
    for dir in dirs {
        if let Ok(Some(_)) = mark_project_dirty(paths, config, &dir) {
            count += 1;
        }
    }
    Ok((count, parsed.fully_idle.unwrap_or(false)))
}

fn load_upload_queue_unlocked(paths: &AppPaths) -> Result<UploadQueueFile> {
    let f = paths.upload_queue_file();
    if !f.is_file() {
        return Ok(UploadQueueFile::default());
    }
    let raw = fs::read_to_string(&f).map_err(|e| AgySyncError::io_path(&f, e))?;
    let clean = raw.trim_start_matches('\u{FEFF}').trim();
    if clean.is_empty() {
        return Ok(UploadQueueFile::default());
    }
    Ok(serde_json::from_str(clean)?)
}

fn save_upload_queue_unlocked(paths: &AppPaths, queue: &UploadQueueFile) -> Result<()> {
    let serialized = serde_json::to_string_pretty(queue)?;
    atomic_write_str(&paths.upload_queue_file(), &format!("{serialized}\n"))
}

pub fn load_upload_queue(paths: &AppPaths) -> Result<UploadQueueFile> {
    with_queue_file_lock(paths, || load_upload_queue_unlocked(paths))
}

pub fn save_upload_queue(paths: &AppPaths, queue: &UploadQueueFile) -> Result<()> {
    with_queue_file_lock(paths, || save_upload_queue_unlocked(paths, queue))
}

pub fn is_job_active(status: UploadJobStatus) -> bool {
    matches!(
        status,
        UploadJobStatus::Pending
            | UploadJobStatus::Compressing
            | UploadJobStatus::Uploading
            | UploadJobStatus::Verifying
            | UploadJobStatus::CleaningOld
    )
}

pub fn has_active_uploads(paths: &AppPaths) -> bool {
    load_upload_queue(paths)
        .map(|q| q.jobs.iter().any(|j| is_job_active(j.status)))
        .unwrap_or(false)
}

/// Returns `true` if another worker process/thread currently holds `worker.lock`.
pub fn is_worker_running(paths: &AppPaths) -> bool {
    let lock_path = paths.worker_lock_file();
    if !lock_path.exists() {
        return false;
    }
    let Ok(file) = OpenOptions::new().read(true).write(true).open(&lock_path) else {
        // Treat unreadable/locked open errors conservatively as busy to avoid duplicate workers.
        return true;
    };
    match file.try_lock_exclusive() {
        Ok(()) => {
            let _ = file.unlock();
            false
        }
        Err(_) => true,
    }
}

/// Reset any orphaned in-progress jobs (`Compressing`/`Uploading`/`Verifying`/`CleaningOld`)
/// back to `Pending` when no worker holds `worker.lock` (e.g., after an abrupt shutdown or update).
pub fn recover_orphaned_jobs(paths: &AppPaths) -> Result<usize> {
    if is_worker_running(paths) {
        return Ok(0);
    }
    with_queue_file_lock(paths, || {
        let mut queue = load_upload_queue_unlocked(paths)?;
        let mut recovered = 0usize;
        let now = Utc::now();
        for job in &mut queue.jobs {
            if matches!(
                job.status,
                UploadJobStatus::Compressing
                    | UploadJobStatus::Uploading
                    | UploadJobStatus::Verifying
                    | UploadJobStatus::CleaningOld
            ) {
                job.status = UploadJobStatus::Pending;
                job.bytes_processed = 0;
                job.parts_uploaded = 0;
                job.speed_bytes_per_sec = 0;
                job.updated_at = now;
                recovered += 1;
            }
        }
        if recovered > 0 {
            save_upload_queue_unlocked(paths, &queue)?;
        }
        Ok(recovered)
    })
}

/// Add a project upload job to `~/.agysync/upload_queue.json`, deduplicating any existing
/// active job for the same `project_id`.
pub fn enqueue_project_upload(
    paths: &AppPaths,
    project: &DiscoveredProject,
    preferred_provider: Option<BundleProviderKind>,
    gofile_consent_granted: bool,
) -> Result<UploadJob> {
    with_queue_file_lock(paths, || {
        let mut queue = load_upload_queue_unlocked(paths)?;
        if let Some(existing) = queue
            .jobs
            .iter_mut()
            .find(|j| j.project_id == project.project_id && is_job_active(j.status))
        {
            clear_job_canceled_in_memory(&existing.job_id);
            if gofile_consent_granted {
                existing.gofile_consent_granted = true;
            }
            if preferred_provider.is_some() {
                existing.preferred_provider = preferred_provider;
            }
            let cloned = existing.clone();
            save_upload_queue_unlocked(paths, &queue)?;
            return Ok(cloned);
        }

        // Prune superseded finished/failed/canceled jobs for this same project so the queue stays clean.
        queue.jobs.retain(|j| {
            j.project_id != project.project_id
                || is_job_active(j.status)
                || j.status == UploadJobStatus::AwaitingGofileConsent
        });

        let now = Utc::now();
        let job = UploadJob {
            job_id: Uuid::new_v4().simple().to_string()[..12].to_string(),
            session: paths.session,
            project_id: project.project_id.clone(),
            project_name: project.name.clone(),
            local_path: project.local_path.clone(),
            status: UploadJobStatus::Pending,
            preferred_provider,
            gofile_consent_granted,
            total_bytes: project.estimated_source_bytes,
            bytes_processed: 0,
            total_parts: 0,
            parts_uploaded: 0,
            speed_bytes_per_sec: 0,
            retries: 0,
            created_at: now,
            updated_at: now,
            last_error: None,
        };
        queue.jobs.push(job.clone());
        // Trim old completed history beyond last 50 jobs so file stays tiny.
        if queue.jobs.len() > 50 {
            let mut active: Vec<UploadJob> = queue
                .jobs
                .iter()
                .filter(|j| {
                    is_job_active(j.status) || j.status == UploadJobStatus::AwaitingGofileConsent
                })
                .cloned()
                .collect();
            let mut finished: Vec<UploadJob> = queue
                .jobs
                .iter()
                .filter(|j| {
                    !is_job_active(j.status) && j.status != UploadJobStatus::AwaitingGofileConsent
                })
                .cloned()
                .collect();
            if finished.len() > 30 {
                finished = finished.split_off(finished.len() - 30);
            }
            active.extend(finished);
            queue.jobs = active;
        }

        save_upload_queue_unlocked(paths, &queue)?;
        Ok(job)
    })
}

/// Move all projects recorded in `dirty_projects.json` into `upload_queue.json`, removing only
/// entries that were actually enqueued so concurrent Stop-hook marks are never lost.
pub fn enqueue_all_dirty_projects(
    paths: &AppPaths,
    config: &SyncConfig,
) -> Result<Vec<UploadJob>> {
    let effective = paths.with_config_overrides(config);
    let snapshot = with_dirty_file_lock(&effective, || load_dirty_projects(&effective))?;
    if snapshot.projects.is_empty() {
        return Ok(Vec::new());
    }

    let transfers = load_transfers_manifest(&effective).ok();
    let opts = ProjectDiscoveryOptions {
        current_os: Some(OsKind::current().as_str().to_string()),
        extra_excludes: config.transfers.extra_bundle_excludes.clone(),
    };

    let mut enqueued = Vec::new();
    let mut processed_ids = Vec::new();
    for entry in snapshot.projects.values() {
        if !entry.local_path.is_dir() {
            continue;
        }
        let ws = config
            .workspaces
            .iter()
            .find(|w| w.project_id.as_deref() == Some(entry.project_id.as_str()));
        if let Ok(proj) = inspect_project_dir(
            &entry.local_path,
            ws,
            transfers.as_ref(),
            opts.current_os.as_deref().unwrap_or("windows"),
            &opts.extra_excludes,
        ) {
            if let Ok(job) = enqueue_project_upload(&effective, &proj, None, false) {
                processed_ids.push(entry.project_id.clone());
                enqueued.push(job);
            }
        }
    }

    if !processed_ids.is_empty() {
        let _ = with_dirty_file_lock(&effective, || {
            let mut latest = load_dirty_projects(&effective)?;
            latest.schema_version = 1;
            for pid in &processed_ids {
                let keep_newer = match (latest.projects.get(pid), snapshot.projects.get(pid)) {
                    (Some(cur), Some(old)) => cur.marked_at > old.marked_at,
                    _ => false,
                };
                if !keep_newer {
                    latest.projects.remove(pid);
                }
            }
            save_dirty_projects(&effective, &latest)
        });
    }

    Ok(enqueued)
}

pub fn cancel_upload_job(paths: &AppPaths, job_id: &str) -> Result<bool> {
    mark_job_canceled_in_memory(job_id);
    with_queue_file_lock(paths, || {
        let mut queue = load_upload_queue_unlocked(paths)?;
        let mut changed = false;
        for job in &mut queue.jobs {
            if job.job_id == job_id
                && matches!(
                    job.status,
                    UploadJobStatus::Pending
                        | UploadJobStatus::Compressing
                        | UploadJobStatus::Uploading
                        | UploadJobStatus::Verifying
                        | UploadJobStatus::CleaningOld
                        | UploadJobStatus::AwaitingGofileConsent
                        | UploadJobStatus::Failed
                )
            {
                job.status = UploadJobStatus::Canceled;
                job.speed_bytes_per_sec = 0;
                job.updated_at = Utc::now();
                changed = true;
            }
        }
        if changed {
            save_upload_queue_unlocked(paths, &queue)?;
        }
        Ok(changed)
    })
}

/// Atomically cancel ALL active or awaiting upload jobs in a single locked write.
pub fn cancel_all_active_uploads(paths: &AppPaths) -> Result<usize> {
    with_queue_file_lock(paths, || {
        let mut queue = load_upload_queue_unlocked(paths)?;
        let mut count = 0usize;
        let now = Utc::now();
        for job in &mut queue.jobs {
            if is_job_active(job.status) || job.status == UploadJobStatus::AwaitingGofileConsent {
                mark_job_canceled_in_memory(&job.job_id);
                job.status = UploadJobStatus::Canceled;
                job.speed_bytes_per_sec = 0;
                job.updated_at = now;
                count += 1;
            }
        }
        if count > 0 {
            save_upload_queue_unlocked(paths, &queue)?;
        }
        Ok(count)
    })
}

/// Remove a non-active job (Failed / Canceled / Done) from `upload_queue.json`.
pub fn dismiss_upload_job(paths: &AppPaths, job_id: &str) -> Result<bool> {
    with_queue_file_lock(paths, || {
        let mut queue = load_upload_queue_unlocked(paths)?;
        let before = queue.jobs.len();
        queue
            .jobs
            .retain(|j| !(j.job_id == job_id && !j.status.is_active()));
        let changed = queue.jobs.len() != before;
        if changed {
            save_upload_queue_unlocked(paths, &queue)?;
        }
        Ok(changed)
    })
}

pub fn retry_upload_job(paths: &AppPaths, job_id: &str) -> Result<bool> {
    clear_job_canceled_in_memory(job_id);
    with_queue_file_lock(paths, || {
        let mut queue = load_upload_queue_unlocked(paths)?;
        let mut changed = false;
        for job in &mut queue.jobs {
            if job.job_id == job_id {
                job.status = UploadJobStatus::Pending;
                job.last_error = None;
                job.updated_at = Utc::now();
                changed = true;
            }
        }
        if changed {
            save_upload_queue_unlocked(paths, &queue)?;
        }
        Ok(changed)
    })
}

pub fn grant_gofile_consent_and_retry(paths: &AppPaths, job_id: &str) -> Result<bool> {
    clear_job_canceled_in_memory(job_id);
    with_queue_file_lock(paths, || {
        let mut queue = load_upload_queue_unlocked(paths)?;
        let mut changed = false;
        for job in &mut queue.jobs {
            if job.job_id == job_id {
                job.gofile_consent_granted = true;
                job.preferred_provider = Some(BundleProviderKind::Gofile);
                job.status = UploadJobStatus::Pending;
                job.last_error = None;
                job.updated_at = Utc::now();
                changed = true;
            }
        }
        if changed {
            save_upload_queue_unlocked(paths, &queue)?;
        }
        Ok(changed)
    })
}

/// Spawn `agysync-cli worker run --quiet` fully detached from the parent process
/// (`DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW` on Windows, `setsid` on Unix)
/// so uploads keep running even if Antigravity or the GUI exits immediately.
pub fn spawn_detached_worker(cli_binary: &Path, paths: &AppPaths) -> std::io::Result<()> {
    let mut cmd = Command::new(cli_binary);
    cmd.args(["worker", "run", "--quiet", "--session", paths.session.as_str()])
        .env("AGYSYNC_HOME", &paths.home_dir)
        .env("AGYSYNC_GEMINI_DIR", &paths.gemini_dir)
        .env("AGYSYNC_DIR", &paths.agysync_dir)
        .env("AGYSYNC_OPENCODE_CONFIG_DIR", &paths.opencode_config_dir)
        .env("AGYSYNC_OPENCODE_DATA_DIR", &paths.opencode_data_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    #[cfg(target_os = "windows")]
    {
        cmd.creation_flags(DETACHED_WORKER_FLAGS);
    }

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        unsafe {
            cmd.pre_exec(|| {
                // Start a new session so closing parent terminal/app does not send SIGHUP.
                let _ = libc_setsid();
                Ok(())
            });
        }
    }

    let mut child = cmd.spawn()?;
    #[cfg(unix)]
    {
        // Reap detached child if parent stays alive long enough to avoid zombie table entries.
        std::thread::spawn(move || {
            let _ = child.wait();
        });
    }
    #[cfg(not(unix))]
    let _ = &mut child;
    Ok(())
}

#[cfg(unix)]
extern "C" {
    #[link_name = "setsid"]
    fn libc_setsid() -> i32;
}

/// Process all `Pending` jobs in `~/.agysync/upload_queue.json` under an exclusive worker lock.
/// If another worker already holds `worker.lock`, exits gracefully with an empty summary.
pub fn process_upload_queue(
    paths: &AppPaths,
    config: &SyncConfig,
    github_token: Option<&str>,
    endpoints: &WorkerEndpoints,
    clock: &dyn Clock,
) -> Result<QueueProcessSummary> {
    process_upload_queue_with_callback(paths, config, github_token, endpoints, clock, None)
}

type QueueChangeCallback<'a> = &'a (dyn Fn(&UploadQueueFile) + Send + Sync);

/// Parallel batch upload engine:
/// 1. Recovers any orphaned in-progress jobs left behind by a previously interrupted worker.
/// 2. Compresses and uploads up to 4 projects concurrently (`std::thread::scope`).
/// 3. Commits & pushes `vault/transfers.json` ONCE per batch (eliminating N-1 Git pushes).
/// 4. Immediately marks all pushed jobs `Done` and emits live queue callbacks, then cleans up
///    replaced same-OS remote releases in parallel.
pub fn process_upload_queue_with_callback(
    paths: &AppPaths,
    config: &SyncConfig,
    github_token: Option<&str>,
    endpoints: &WorkerEndpoints,
    clock: &dyn Clock,
    on_queue_change: Option<QueueChangeCallback<'_>>,
) -> Result<QueueProcessSummary> {
    const BATCH_CONCURRENCY: usize = 4;

    let effective = paths.with_config_overrides(config);
    effective.ensure_agysync_dir()?;

    let lock_path = effective.worker_lock_file();
    let lock_file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|e| AgySyncError::io_path(&lock_path, e))?;

    if lock_file.try_lock_exclusive().is_err() {
        // Another worker thread/process is already actively draining the queue.
        return Ok(QueueProcessSummary::default());
    }

    // Recover any orphaned in-progress jobs now that we exclusively own `worker.lock`.
    {
        let mut q = load_upload_queue(&effective)?;
        let mut recovered = false;
        let now = Utc::now();
        for job in &mut q.jobs {
            if matches!(
                job.status,
                UploadJobStatus::Compressing
                    | UploadJobStatus::Uploading
                    | UploadJobStatus::Verifying
                    | UploadJobStatus::CleaningOld
            ) {
                job.status = UploadJobStatus::Pending;
                job.bytes_processed = 0;
                job.parts_uploaded = 0;
                job.speed_bytes_per_sec = 0;
                job.updated_at = now;
                recovered = true;
            }
        }
        if recovered {
            save_upload_queue(&effective, &q)?;
            if let Some(cb) = on_queue_change {
                cb(&q);
            }
        }
    }

    let gh_client = match (&endpoints.github_api_base, &endpoints.github_upload_base) {
        (Some(api), Some(up)) => GitHubReleasesClient::with_endpoints(api, up)?,
        (Some(api), None) => GitHubReleasesClient::with_endpoints(api, api)?,
        _ => GitHubReleasesClient::new()?,
    };
    let gofile_client = match &endpoints.gofile_api_base {
        Some(api) => GofileClient::with_endpoints(api, endpoints.gofile_upload_url.clone())?,
        None => GofileClient::new()?,
    };

    // Bootstrap empty Vault repo ONCE before fanning out parallel uploads so threads never race.
    if config.git.remote_url.is_some()
        && !crate::git_engine::GitEngine::new(&effective.vault_dir).has_head_commit()
    {
        let _ = crate::auth::ensure_vault_not_empty(
            &effective,
            config,
            github_token,
            endpoints.allow_local_only_vault,
        );
    }

    let mut summary = QueueProcessSummary::default();
    let machine_name = effective_machine_name(config);
    let machine_id = match config
        .machine_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(existing) => existing.to_string(),
        None => {
            let mut persisted_cfg = load_config(paths).unwrap_or_else(|_| config.clone());
            ensure_persisted_machine_id(paths, &mut persisted_cfg)
        }
    };

    let mutate_queue = |f: &dyn Fn(&mut UploadQueueFile)| -> Result<()> {
        let maybe_snapshot = with_queue_file_lock(&effective, || {
            let mut queue = load_upload_queue_unlocked(&effective)?;
            f(&mut queue);
            save_upload_queue_unlocked(&effective, &queue)?;
            Ok(on_queue_change.is_some().then_some(queue))
        })?;
        if let (Some(cb), Some(snapshot)) = (on_queue_change, maybe_snapshot) {
            cb(&snapshot);
        }
        Ok(())
    };

    enum JobStageOutcome {
        Ready {
            job_id: String,
            bundle: Box<crate::models::BundleRecord>,
            elapsed_secs: f64,
        },
        Canceled {
            job_id: String,
            partial_bundle: Option<Box<crate::models::BundleRecord>>,
        },
        NeedsGofileConsent {
            job_id: String,
            total_size_bytes: u64,
            reason: String,
            privacy_warning: String,
        },
        Failed {
            job_id: String,
            error: String,
        },
    }

    loop {
        let batch: Vec<UploadJob> = with_queue_file_lock(&effective, || {
            let queue = load_upload_queue_unlocked(&effective)?;
            Ok(queue
                .jobs
                .iter()
                .filter(|j| j.status == UploadJobStatus::Pending)
                .take(BATCH_CONCURRENCY)
                .cloned()
                .collect())
        })?;

        if batch.is_empty() {
            break;
        }

        let batch_started = Instant::now();
        summary.processed += batch.len();

        let batch_ids: Vec<String> = batch.iter().map(|j| j.job_id.clone()).collect();
        mutate_queue(&|q| {
            let now = Utc::now();
            for j in &mut q.jobs {
                if batch_ids.contains(&j.job_id) && j.status == UploadJobStatus::Pending {
                    j.status = UploadJobStatus::Compressing;
                    j.updated_at = now;
                }
            }
        })?;

        // Phase 1+2: Compress and upload all jobs in this batch CONCURRENTLY!
        let stage_results: Vec<JobStageOutcome> = std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(batch.len());
            for job in &batch {
                let effective_ref = &effective;
                let gh_ref = &gh_client;
                let gf_ref = &gofile_client;
                let machine_name_ref = &machine_name;
                let machine_id_ref = &machine_id;
                let mutate_ref = &mutate_queue;

                handles.push(scope.spawn(move || {
                    let started_at = Instant::now();
                    let job_id = job.job_id.clone();

                    if is_job_canceled(effective_ref, &job_id) {
                        return JobStageOutcome::Canceled {
                            job_id,
                            partial_bundle: None,
                        };
                    }

                    if !job.local_path.is_dir() {
                        return JobStageOutcome::Failed {
                            job_id,
                            error: format!(
                                "Project directory does not exist: {}",
                                job.local_path.display()
                            ),
                        };
                    }

                    let ws_match = config
                        .workspaces
                        .iter()
                        .find(|w| w.project_id.as_deref() == Some(job.project_id.as_str()));

                    let is_git_repo = job.local_path.join(".git").exists();
                    let git_remote = if is_git_repo {
                        quick_git_remote(&job.local_path)
                    } else {
                        None
                    };
                    let project = DiscoveredProject {
                        project_id: job.project_id.clone(),
                        name: job.project_name.clone(),
                        local_path: job.local_path.clone(),
                        is_git_repo,
                        git_remote,
                        git_head_sha: None,
                        has_local_changes: true,
                        latest_mtime_unix_secs: 0,
                        estimated_source_bytes: job.total_bytes,
                        alias: ws_match.map(|w| w.alias.clone()),
                        synced_bundle_sha256: ws_match
                            .and_then(|w| w.last_synced_sha256.clone()),
                    };

                    let req = PublishRequest {
                        project: &project,
                        os: OsKind::current(),
                        machine_name: machine_name_ref.clone(),
                        machine_id: Some(machine_id_ref.clone()),
                        preferred_provider: job.preferred_provider,
                        gofile_consent_granted: job.gofile_consent_granted,
                        github_token,
                        allow_local_only_vault: endpoints.allow_local_only_vault,
                    };

                    let mut last_persisted_stage = String::new();
                    let mut last_persisted_at = Instant::now() - Duration::from_secs(1);
                    let mut last_persisted_parts = 0usize;

                    let res = upload_project_bundle_stage(
                        effective_ref,
                        config,
                        &req,
                        gh_ref,
                        gf_ref,
                        clock,
                        |stage, bytes_done, total_bytes, parts_done, total_parts| {
                            let stage_changed = stage != last_persisted_stage;
                            let parts_changed = parts_done != last_persisted_parts;
                            let elapsed_since_write =
                                last_persisted_at.elapsed() >= Duration::from_millis(250);
                            if stage_changed || parts_changed || elapsed_since_write {
                                last_persisted_stage = stage.to_string();
                                last_persisted_parts = parts_done;
                                last_persisted_at = Instant::now();
                                let elapsed = started_at.elapsed().as_secs_f64().max(0.05);
                                let speed = (bytes_done as f64 / elapsed) as u64;
                                let status = match stage {
                                    "compressing" => UploadJobStatus::Compressing,
                                    "uploading" => UploadJobStatus::Uploading,
                                    "verifying" => UploadJobStatus::Verifying,
                                    "cleaning_old" => UploadJobStatus::CleaningOld,
                                    _ => UploadJobStatus::Uploading,
                                };
                                let _ = mutate_ref(&|q| {
                                    if let Some(j) =
                                        q.jobs.iter_mut().find(|j| j.job_id == job_id)
                                    {
                                        if j.status == UploadJobStatus::Canceled {
                                            return;
                                        }
                                        j.status = status;
                                        j.bytes_processed = bytes_done;
                                        if total_bytes > 0 {
                                            j.total_bytes = total_bytes;
                                        }
                                        j.parts_uploaded = parts_done;
                                        j.total_parts = total_parts;
                                        j.speed_bytes_per_sec = speed;
                                        j.updated_at = Utc::now();
                                    }
                                });
                            }
                        },
                    );

                    match res {
                        Ok(StagedUpload::Ready(bundle)) => {
                            if is_job_canceled(effective_ref, &job_id) {
                                JobStageOutcome::Canceled {
                                    job_id,
                                    partial_bundle: Some(bundle),
                                }
                            } else {
                                JobStageOutcome::Ready {
                                    job_id,
                                    bundle,
                                    elapsed_secs: started_at.elapsed().as_secs_f64().max(0.05),
                                }
                            }
                        }
                        Ok(StagedUpload::NeedsGofileConsent {
                            total_size_bytes,
                            reason,
                            privacy_warning,
                        }) => {
                            if is_job_canceled(effective_ref, &job_id) {
                                JobStageOutcome::Canceled {
                                    job_id,
                                    partial_bundle: None,
                                }
                            } else {
                                JobStageOutcome::NeedsGofileConsent {
                                    job_id,
                                    total_size_bytes,
                                    reason,
                                    privacy_warning,
                                }
                            }
                        }
                        Err(e) => {
                            if is_job_canceled(effective_ref, &job_id) {
                                JobStageOutcome::Canceled {
                                    job_id,
                                    partial_bundle: None,
                                }
                            } else {
                                JobStageOutcome::Failed {
                                    job_id,
                                    error: e.to_string(),
                                }
                            }
                        }
                    }
                }));
            }

            handles
                .into_iter()
                .map(|h| {
                    h.join().unwrap_or_else(|_| JobStageOutcome::Failed {
                        job_id: String::new(),
                        error: "Upload worker thread panicked".to_string(),
                    })
                })
                .collect()
        });

        let mut ready_items: Vec<(String, crate::models::BundleRecord, f64)> = Vec::new();
        for outcome in stage_results {
            match outcome {
                JobStageOutcome::Ready {
                    job_id,
                    bundle,
                    elapsed_secs,
                } => ready_items.push((job_id, *bundle, elapsed_secs)),
                JobStageOutcome::Canceled {
                    job_id,
                    partial_bundle,
                } => {
                    clear_job_canceled_in_memory(&job_id);
                    if let Some(bundle) = partial_bundle {
                        // Roll back the canceled newly-uploaded release so no orphan remains on GitHub.
                        let _ = cleanup_previous_same_os_bundle(
                            config,
                            &bundle,
                            github_token,
                            &gh_client,
                            &gofile_client,
                        );
                    }
                    append_log(&effective, "INFO", &format!("Worker job {job_id} canceled by user"));
                }
                JobStageOutcome::NeedsGofileConsent {
                    job_id,
                    total_size_bytes,
                    reason,
                    privacy_warning,
                } => {
                    summary.awaiting_consent += 1;
                    let msg = format!("{reason} {privacy_warning}");
                    let _ = mutate_queue(&|q| {
                        if let Some(j) = q.jobs.iter_mut().find(|j| j.job_id == job_id) {
                            j.status = UploadJobStatus::AwaitingGofileConsent;
                            j.total_bytes = total_size_bytes;
                            j.last_error = Some(msg.clone());
                            j.updated_at = Utc::now();
                        }
                    });
                    append_log(
                        &effective,
                        "WARN",
                        &format!("Worker job {job_id} awaiting Gofile consent"),
                    );
                }
                JobStageOutcome::Failed { job_id, error } => {
                    summary.failed += 1;
                    if !job_id.is_empty() {
                        let _ = mutate_queue(&|q| {
                            if let Some(j) = q.jobs.iter_mut().find(|j| j.job_id == job_id) {
                                j.retries += 1;
                                j.status = UploadJobStatus::Failed;
                                j.last_error = Some(error.clone());
                                j.updated_at = Utc::now();
                            }
                        });
                    }
                    append_log(
                        &effective,
                        "ERROR",
                        &format!("Worker job {job_id} failed: {error}"),
                    );
                }
            }
        }

        if ready_items.is_empty() {
            continue;
        }

        // Phase 3: ONE single batched commit & push of `transfers.json` for all uploaded projects!
        let push_started = Instant::now();
        let bundles_to_commit: Vec<crate::models::BundleRecord> =
            ready_items.iter().map(|(_, b, _)| b.clone()).collect();
        match commit_and_push_bundle_records_batch(
            &effective,
            config,
            github_token,
            &bundles_to_commit,
            endpoints.allow_local_only_vault,
        ) {
            Ok(committed_pairs) => {
                let push_ms = push_started.elapsed().as_millis();
                let total_batch_ms = batch_started.elapsed().as_millis();
                summary.succeeded += ready_items.len();

                // Mark ALL pushed jobs `Done` IMMEDIATELY so the UI shows green ticks right away!
                mutate_queue(&|q| {
                    let now = Utc::now();
                    for (job_id, bundle, elapsed_secs) in &ready_items {
                        let speed = (bundle.total_size_bytes as f64 / *elapsed_secs) as u64;
                        if let Some(j) = q.jobs.iter_mut().find(|j| &j.job_id == job_id) {
                            j.status = UploadJobStatus::Done;
                            j.total_bytes = bundle.total_size_bytes;
                            j.bytes_processed = bundle.total_size_bytes;
                            j.total_parts = bundle.parts.len();
                            j.parts_uploaded = bundle.parts.len();
                            j.speed_bytes_per_sec = speed;
                            j.last_error = None;
                            j.updated_at = now;
                        }
                    }
                })?;

                for (_, bundle, _) in &ready_items {
                    append_log(
                        &effective,
                        "INFO",
                        &format!(
                            "Worker published {} ({} bytes) via {:?} [batch={}ms, git_push={}ms]",
                            bundle.project_name,
                            bundle.total_size_bytes,
                            bundle.provider,
                            total_batch_ms,
                            push_ms
                        ),
                    );
                }

                // Phase 4: ONLY AFTER `git push` succeeded, delete replaced same-OS releases in parallel!
                let to_delete: Vec<crate::models::BundleRecord> = committed_pairs
                    .into_iter()
                    .filter_map(|(_, prev)| prev)
                    .collect();
                if !to_delete.is_empty() {
                    std::thread::scope(|scope| {
                        for prev in &to_delete {
                            let gh_ref = &gh_client;
                            let gf_ref = &gofile_client;
                            scope.spawn(move || {
                                let _ = cleanup_previous_same_os_bundle(
                                    config,
                                    prev,
                                    github_token,
                                    gh_ref,
                                    gf_ref,
                                );
                            });
                        }
                    });
                }
            }
            Err(e) => {
                let msg = e.to_string();
                summary.failed += ready_items.len();
                let _ = mutate_queue(&|q| {
                    let now = Utc::now();
                    for (job_id, _, _) in &ready_items {
                        if let Some(j) = q.jobs.iter_mut().find(|j| &j.job_id == job_id) {
                            j.retries += 1;
                            j.status = UploadJobStatus::Failed;
                            j.last_error = Some(msg.clone());
                            j.updated_at = now;
                        }
                    }
                });
                append_log(
                    &effective,
                    "ERROR",
                    &format!("Batched transfers.json push failed: {msg}"),
                );
            }
        }
    }

    // Never unlink worker.lock on exit to prevent cross-process inode lock races.
    let _ = lock_file.unlock();
    Ok(summary)
}

fn quick_git_remote(dir: &Path) -> Option<String> {
    let dot_git = dir.join(".git");
    let git_dir = if dot_git.is_dir() {
        dot_git
    } else if dot_git.is_file() {
        let ptr = fs::read_to_string(&dot_git).ok()?;
        let rest = ptr.trim().strip_prefix("gitdir:")?.trim();
        let resolved = PathBuf::from(rest);
        if resolved.is_absolute() {
            resolved
        } else {
            dir.join(resolved)
        }
    } else {
        return None;
    };
    let git_cfg_path = git_dir.join("config");
    let raw = fs::read_to_string(git_cfg_path).ok()?;
    let mut in_origin = false;
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            in_origin = trimmed.eq_ignore_ascii_case(r#"[remote "origin"]"#);
            continue;
        }
        if in_origin {
            if let Some((k, v)) = trimmed.split_once('=') {
                if k.trim().eq_ignore_ascii_case("url") {
                    let url = v.trim();
                    if !url.is_empty() {
                        return Some(url.to_string());
                    }
                }
            }
        }
    }
    None
}

/// Convenience wrapper for production CLI/GUI worker execution using default endpoints & clock.
pub fn run_worker_default(
    paths: &AppPaths,
    config: &SyncConfig,
    github_token: Option<&str>,
) -> Result<QueueProcessSummary> {
    let endpoints = WorkerEndpoints::from_env();
    process_upload_queue(paths, config, github_token, &endpoints, &SystemClock)
}
