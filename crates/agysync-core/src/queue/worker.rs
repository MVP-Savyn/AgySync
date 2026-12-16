use crate::config::{
    atomic_write_str, current_machine_name, ensure_persisted_machine_id, load_config, AppPaths,
};
use crate::error::{AgySyncError, Result};
use crate::logging::append_log;
use crate::models::{
    BundleProviderKind, DirtyProjectEntry, DirtyProjectsFile, DiscoveredProject, OsKind,
    SyncConfig, UploadJob, UploadJobStatus, UploadQueueFile,
};
use crate::projects::discovery::{inspect_project_dir, ProjectDiscoveryOptions};
use crate::providers::{
    load_transfers_manifest, publish_project_bundle, GitHubReleasesClient, GofileClient,
    PublishOutcome, PublishRequest,
};
use crate::vault_sync::{Clock, SystemClock};
use chrono::Utc;
use fs2::FileExt;
use serde::Deserialize;
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;
use uuid::Uuid;

#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;

#[cfg(target_os = "windows")]
const DETACHED_WORKER_FLAGS: u32 = 0x0000_0008 | 0x0000_0200 | 0x0800_0000;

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
    pub fn from_env() -> Self {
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

    let mut dirty = load_dirty_projects(&effective)?;
    dirty.schema_version = 1;
    let entry = DirtyProjectEntry {
        project_id: project.project_id.clone(),
        project_name: project.name,
        local_path: project.local_path,
        marked_at: Utc::now(),
    };
    dirty.projects.insert(project.project_id, entry.clone());
    save_dirty_projects(&effective, &dirty)?;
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

pub fn load_upload_queue(paths: &AppPaths) -> Result<UploadQueueFile> {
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

pub fn save_upload_queue(paths: &AppPaths, queue: &UploadQueueFile) -> Result<()> {
    let serialized = serde_json::to_string_pretty(queue)?;
    atomic_write_str(&paths.upload_queue_file(), &format!("{serialized}\n"))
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

/// Add a project upload job to `~/.agysync/upload_queue.json`, deduplicating any existing
/// active job for the same `project_id`.
pub fn enqueue_project_upload(
    paths: &AppPaths,
    project: &DiscoveredProject,
    preferred_provider: Option<BundleProviderKind>,
    gofile_consent_granted: bool,
) -> Result<UploadJob> {
    let mut queue = load_upload_queue(paths)?;
    if let Some(existing) = queue
        .jobs
        .iter_mut()
        .find(|j| j.project_id == project.project_id && is_job_active(j.status))
    {
        if gofile_consent_granted {
            existing.gofile_consent_granted = true;
        }
        if preferred_provider.is_some() {
            existing.preferred_provider = preferred_provider;
        }
        let cloned = existing.clone();
        save_upload_queue(paths, &queue)?;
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
            .filter(|j| is_job_active(j.status) || j.status == UploadJobStatus::AwaitingGofileConsent)
            .cloned()
            .collect();
        let mut finished: Vec<UploadJob> = queue
            .jobs
            .iter()
            .filter(|j| !is_job_active(j.status) && j.status != UploadJobStatus::AwaitingGofileConsent)
            .cloned()
            .collect();
        if finished.len() > 30 {
            finished = finished.split_off(finished.len() - 30);
        }
        active.extend(finished);
        queue.jobs = active;
    }

    save_upload_queue(paths, &queue)?;
    Ok(job)
}

/// Move all projects recorded in `dirty_projects.json` into `upload_queue.json`.
pub fn enqueue_all_dirty_projects(
    paths: &AppPaths,
    config: &SyncConfig,
) -> Result<Vec<UploadJob>> {
    let effective = paths.with_config_overrides(config);
    let dirty = load_dirty_projects(&effective)?;
    if dirty.projects.is_empty() {
        return Ok(Vec::new());
    }

    let transfers = load_transfers_manifest(&effective).ok();
    let opts = ProjectDiscoveryOptions {
        current_os: Some(OsKind::current().as_str().to_string()),
        extra_excludes: config.transfers.extra_bundle_excludes.clone(),
    };

    let mut enqueued = Vec::new();
    for entry in dirty.projects.values() {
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
                enqueued.push(job);
            }
        }
    }

    // Clear dirty markers once safely persisted into upload_queue.json.
    save_dirty_projects(
        &effective,
        &DirtyProjectsFile {
            schema_version: 1,
            ..Default::default()
        },
    )?;

    Ok(enqueued)
}

pub fn cancel_upload_job(paths: &AppPaths, job_id: &str) -> Result<bool> {
    let mut queue = load_upload_queue(paths)?;
    let mut changed = false;
    for job in &mut queue.jobs {
        if job.job_id == job_id
            && matches!(
                job.status,
                UploadJobStatus::Pending | UploadJobStatus::AwaitingGofileConsent | UploadJobStatus::Failed
            )
        {
            job.status = UploadJobStatus::Canceled;
            job.updated_at = Utc::now();
            changed = true;
        }
    }
    if changed {
        save_upload_queue(paths, &queue)?;
    }
    Ok(changed)
}

/// Remove a non-active job (Failed / Canceled / Done) from `upload_queue.json`.
pub fn dismiss_upload_job(paths: &AppPaths, job_id: &str) -> Result<bool> {
    let mut queue = load_upload_queue(paths)?;
    let before = queue.jobs.len();
    queue
        .jobs
        .retain(|j| !(j.job_id == job_id && !j.status.is_active()));
    let changed = queue.jobs.len() != before;
    if changed {
        save_upload_queue(paths, &queue)?;
    }
    Ok(changed)
}

pub fn retry_upload_job(paths: &AppPaths, job_id: &str) -> Result<bool> {
    let mut queue = load_upload_queue(paths)?;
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
        save_upload_queue(paths, &queue)?;
    }
    Ok(changed)
}

pub fn grant_gofile_consent_and_retry(paths: &AppPaths, job_id: &str) -> Result<bool> {
    let mut queue = load_upload_queue(paths)?;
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
        save_upload_queue(paths, &queue)?;
    }
    Ok(changed)
}

/// Spawn `agysync-cli worker run --quiet` fully detached from the parent process
/// (`DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW` on Windows, `setsid` on Unix)
/// so uploads keep running even if Antigravity or the GUI exits immediately.
pub fn spawn_detached_worker(cli_binary: &Path, paths: &AppPaths) -> std::io::Result<()> {
    let mut cmd = Command::new(cli_binary);
    cmd.args(["worker", "run", "--quiet"])
        .env("AGYSYNC_HOME", &paths.home_dir)
        .env("AGYSYNC_GEMINI_DIR", &paths.gemini_dir)
        .env("AGYSYNC_DIR", &paths.agysync_dir)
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

    let _child = cmd.spawn()?;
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
        // Another detached worker is already actively draining the queue.
        return Ok(QueueProcessSummary::default());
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

    let mut summary = QueueProcessSummary::default();
    let machine_name = current_machine_name();
    let machine_id = match config.machine_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(existing) => existing.to_string(),
        None => {
            let mut persisted_cfg = load_config(paths).unwrap_or_else(|_| config.clone());
            ensure_persisted_machine_id(paths, &mut persisted_cfg)
        }
    };

    loop {
        let queue = load_upload_queue(&effective)?;
        let Some(next_job) = queue
            .jobs
            .iter()
            .find(|j| j.status == UploadJobStatus::Pending)
            .cloned()
        else {
            break;
        };

        summary.processed += 1;
        let started_at = Instant::now();
        let job_id = next_job.job_id.clone();

        update_job_in_queue(&effective, &job_id, |j| {
            j.status = UploadJobStatus::Compressing;
            j.updated_at = Utc::now();
        })?;

        if !next_job.local_path.is_dir() {
            summary.failed += 1;
            let msg = format!(
                "Project directory does not exist: {}",
                next_job.local_path.display()
            );
            append_log(
                &effective,
                "ERROR",
                &format!("Worker job {job_id} missing dir: {msg}"),
            );
            update_job_in_queue(&effective, &job_id, |j| {
                j.status = UploadJobStatus::Failed;
                j.last_error = Some(msg.clone());
                j.updated_at = Utc::now();
            })?;
            continue;
        }

        let ws_match = config
            .workspaces
            .iter()
            .find(|w| w.project_id.as_deref() == Some(next_job.project_id.as_str()));

        // Avoid a redundant full filesystem scan + `git status` right before `archive_project_streaming`
        // walks the directory: construct lightweight project metadata directly from the queued job.
        let is_git_repo = next_job.local_path.join(".git").exists();
        let git_remote = if is_git_repo {
            quick_git_remote(&next_job.local_path)
        } else {
            None
        };
        let project = DiscoveredProject {
            project_id: next_job.project_id.clone(),
            name: next_job.project_name.clone(),
            local_path: next_job.local_path.clone(),
            is_git_repo,
            git_remote,
            git_head_sha: None,
            has_local_changes: true,
            latest_mtime_unix_secs: 0,
            estimated_source_bytes: next_job.total_bytes,
            alias: ws_match.map(|w| w.alias.clone()),
            synced_bundle_sha256: ws_match.and_then(|w| w.last_synced_sha256.clone()),
        };

        let req = PublishRequest {
            project: &project,
            os: OsKind::current(),
            machine_name: machine_name.clone(),
            machine_id: Some(machine_id.clone()),
            preferred_provider: next_job.preferred_provider,
            gofile_consent_granted: next_job.gofile_consent_granted,
            github_token,
            allow_local_only_vault: endpoints.allow_local_only_vault,
        };

        let mut last_persisted_stage = String::new();
        let mut last_persisted_at = Instant::now() - std::time::Duration::from_secs(1);
        let mut last_persisted_parts = 0usize;
        let res = publish_project_bundle(
            &effective,
            config,
            &req,
            &gh_client,
            &gofile_client,
            clock,
            |stage, bytes_done, total_bytes, parts_done, total_parts| {
                let stage_changed = stage != last_persisted_stage;
                let parts_changed = parts_done != last_persisted_parts;
                let elapsed_since_write = last_persisted_at.elapsed() >= std::time::Duration::from_millis(250);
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
                    let _ = update_job_in_queue(&effective, &job_id, |j| {
                        j.status = status;
                        j.bytes_processed = bytes_done;
                        if total_bytes > 0 {
                            j.total_bytes = total_bytes;
                        }
                        j.parts_uploaded = parts_done;
                        j.total_parts = total_parts;
                        j.speed_bytes_per_sec = speed;
                        j.updated_at = Utc::now();
                    });
                }
            },
        );

        match res {
            Ok(PublishOutcome::Published { bundle, .. }) => {
                summary.succeeded += 1;
                let elapsed = started_at.elapsed().as_secs_f64().max(0.05);
                let speed = (bundle.total_size_bytes as f64 / elapsed) as u64;
                update_job_in_queue(&effective, &job_id, |j| {
                    j.status = UploadJobStatus::Done;
                    j.total_bytes = bundle.total_size_bytes;
                    j.bytes_processed = bundle.total_size_bytes;
                    j.total_parts = bundle.parts.len();
                    j.parts_uploaded = bundle.parts.len();
                    j.speed_bytes_per_sec = speed;
                    j.last_error = None;
                    j.updated_at = Utc::now();
                })?;
                append_log(
                    &effective,
                    "INFO",
                    &format!(
                        "Worker published {} ({} bytes) via {:?}",
                        bundle.project_name, bundle.total_size_bytes, bundle.provider
                    ),
                );
            }
            Ok(PublishOutcome::NeedsGofileConsent {
                total_size_bytes,
                reason,
                privacy_warning,
            }) => {
                summary.awaiting_consent += 1;
                let msg = format!("{reason} {privacy_warning}");
                update_job_in_queue(&effective, &job_id, |j| {
                    j.status = UploadJobStatus::AwaitingGofileConsent;
                    j.total_bytes = total_size_bytes;
                    j.last_error = Some(msg.clone());
                    j.updated_at = Utc::now();
                })?;
                append_log(&effective, "WARN", &format!("Worker job {job_id} awaiting Gofile consent"));
            }
            Err(e) => {
                summary.failed += 1;
                let msg = e.to_string();
                update_job_in_queue(&effective, &job_id, |j| {
                    j.retries += 1;
                    j.status = UploadJobStatus::Failed;
                    j.last_error = Some(msg.clone());
                    j.updated_at = Utc::now();
                })?;
                append_log(&effective, "ERROR", &format!("Worker job {job_id} failed: {msg}"));
            }
        }
    }

    let _ = lock_file.unlock();
    let _ = fs::remove_file(&lock_path);
    Ok(summary)
}

fn quick_git_remote(dir: &Path) -> Option<String> {
    let git_cfg_path = dir.join(".git").join("config");
    let raw = fs::read_to_string(git_cfg_path).ok()?;
    let mut in_origin = false;
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            in_origin = trimmed.eq_ignore_ascii_case(r#"[remote "origin"]"#);
            continue;
        }
        if in_origin {
            if let Some(rest) = trimmed.strip_prefix("url") {
                let rest = rest.trim_start();
                if let Some(val) = rest.strip_prefix('=') {
                    let url = val.trim();
                    if !url.is_empty() {
                        return Some(url.to_string());
                    }
                }
            }
        }
    }
    None
}

fn update_job_in_queue<F>(paths: &AppPaths, job_id: &str, mut f: F) -> Result<()>
where
    F: FnMut(&mut UploadJob),
{
    let mut queue = load_upload_queue(paths)?;
    if let Some(job) = queue.jobs.iter_mut().find(|j| j.job_id == job_id) {
        f(job);
    }
    save_upload_queue(paths, &queue)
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
