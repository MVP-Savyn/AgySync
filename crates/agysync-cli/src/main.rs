use agysync_core::auth::{
    complete_github_setup, resolve_active_token_or_recover, resolve_github_client_id,
    GitHubAuthClient, KeyringSecretStore, SecretStore, FALLBACK_PUBLIC_GITHUB_CLIENT_ID,
};
use agysync_core::bundler::{extract_and_link_project, ExtractOptions, ExtractOutcome};
use agysync_core::config::{load_config, AppPaths};
use agysync_core::doctor::run_doctor;
use agysync_core::git_engine::GitEngine;
use agysync_core::hooks::{are_hooks_installed, install_hooks, uninstall_hooks};
use agysync_core::logging::{append_log, read_log_tail};
use agysync_core::manifest::load_state;
use agysync_core::models::{AppSessionKind, BundleProviderKind, BundleRecord, OsKind};
use agysync_core::opencode::{
    discover_opencode_projects, is_opencode_detected, OpenCodeSyncOrchestrator,
};
use agysync_core::projects::{discover_projects, ProjectDiscoveryOptions};
use agysync_core::providers::{
    download_bundle_to_dir, load_transfers_manifest, BundleDownloadResult, GitHubReleasesClient,
    GofileClient, GofileDownloadOutcome,
};
use agysync_core::queue::{
    cancel_upload_job, enqueue_all_dirty_projects, enqueue_project_upload,
    grant_gofile_consent_and_retry, load_dirty_projects, load_upload_queue,
    mark_projects_dirty_from_hook_stdin, process_upload_queue, retry_upload_job,
    spawn_detached_worker, WorkerEndpoints,
};
use agysync_core::skill::{install_skill, is_skill_installed, uninstall_skill};
use agysync_core::sync_orchestrator::SyncOrchestrator;
use agysync_core::vault_sync::SystemClock;
use clap::{Parser, Subcommand, ValueEnum};
use fs2::FileExt;
use std::fs::{self, OpenOptions};
use std::io::{self, IsTerminal, Read};
use std::path::PathBuf;
use std::process::{Command, ExitCode, Stdio};
use std::time::Duration;
use tempfile::TempDir;

#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;

#[cfg(target_os = "windows")]
const DETACHED_FLAGS: u32 = 0x0000_0008 | 0x0000_0200 | 0x0800_0000;

#[derive(Debug, Clone, Copy, ValueEnum, Default)]
enum SessionArg {
    #[default]
    Antigravity,
    Opencode,
}

impl From<SessionArg> for AppSessionKind {
    fn from(v: SessionArg) -> Self {
        match v {
            SessionArg::Antigravity => AppSessionKind::Antigravity,
            SessionArg::Opencode => AppSessionKind::OpenCode,
        }
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "agysync-cli",
    version,
    about = "Headless Antigravity & OpenCode synchronization and project transfer engine"
)]
struct Cli {
    /// Sync session to target (`antigravity` on `main`, or `opencode` on `OpenSync`)
    #[arg(long, value_enum, global = true, default_value_t = SessionArg::Antigravity)]
    session: SessionArg,
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Pull remote updates into Vault and apply atomically to Antigravity
    Pull {
        #[arg(long)]
        quiet: bool,
        #[arg(long, default_value_t = 10)]
        timeout: u64,
        /// Lifecycle hook mode: emits strict `{}` protojson on stdout and always exits 0
        #[arg(long)]
        hook_event: Option<String>,
    },
    /// Export Antigravity changes to Vault, commit locally, and push to remote
    Push {
        /// Spawn a detached background worker and exit immediately (<50 ms)
        #[arg(long)]
        detached: bool,
        #[arg(long)]
        quiet: bool,
        #[arg(long, default_value_t = 10)]
        timeout: u64,
        /// Lifecycle hook mode: emits strict `{}` protojson on stdout and always exits 0
        #[arg(long)]
        hook_event: Option<String>,
        #[arg(long, hide = true)]
        internal_worker: bool,
    },
    /// Run a full pull + push synchronization cycle
    Sync {
        #[arg(long)]
        quiet: bool,
        #[arg(long, default_value_t = 10)]
        timeout: u64,
    },
    /// Lifecycle Stop hook handler: records dirty projects, triggers detached Vault push, and emits `{}`
    HookStop {
        #[arg(long)]
        quiet: bool,
    },
    /// Enqueue all dirty projects into upload_queue.json and spawn detached background worker (<150 ms)
    SessionEnd {
        #[arg(long)]
        quiet: bool,
        #[arg(long)]
        hook_event: Option<String>,
    },
    /// Manage discovered local projects and remote bundles
    Projects {
        #[command(subcommand)]
        action: ProjectsAction,
    },
    /// Package, upload, and restore project bundles across operating systems
    Bundle {
        #[command(subcommand)]
        action: BundleAction,
    },
    /// Inspect or control the persistent background upload queue
    Queue {
        #[command(subcommand)]
        action: QueueAction,
    },
    /// Execute background upload queue worker
    Worker {
        #[command(subcommand)]
        action: WorkerAction,
    },
    /// Authenticate with GitHub (OAuth Device Flow, PAT, or `gh auth token`), provision private Vault repo, and store token in OS keyring
    Login {
        #[arg(long)]
        client_id: Option<String>,
        #[arg(long)]
        token: Option<String>,
        #[arg(long)]
        from_gh: bool,
        #[arg(long, default_value_t = true)]
        install_hooks: bool,
    },
    /// Remove stored GitHub credentials from the native OS keyring
    Logout,
    /// Show current sync state, health, queue, conflicts, and recent commits
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Install Antigravity lifecycle hooks and global SKILL.md
    InstallHooks {
        #[arg(long)]
        cli_path: Option<PathBuf>,
    },
    /// Remove agysync entries from ~/.gemini/config/hooks.json without touching other hooks
    UninstallHooks,
    /// Install or update global Antigravity SKILL.md (~/.gemini/config/skills/agysync/SKILL.md)
    InstallSkill {
        #[arg(long)]
        cli_path: Option<PathBuf>,
    },
    /// Remove ~/.gemini/config/skills/agysync/SKILL.md
    UninstallSkill,
    /// Clean up hooks, SKILL.md, keyring token, and temporary queue/staging files during uninstall
    UninstallCleanup,
    /// Run full environment diagnostics
    Doctor {
        #[arg(long)]
        json: bool,
    },
    /// Print detected paths and loaded configuration as JSON
    Config,
    /// Show recent entries from ~/.agysync/sync.log for terminal troubleshooting
    Logs {
        #[arg(long, default_value_t = 80)]
        lines: usize,
    },
}

#[derive(Debug, Subcommand)]
enum ProjectsAction {
    /// List locally discovered projects and remote bundles from vault/transfers.json
    List {
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum BundleAction {
    /// Package and upload one project or all modified projects
    Push {
        /// Project ID or alias (omit if using `--all`)
        project_id: Option<String>,
        /// Enqueue/upload all discovered projects with local changes
        #[arg(long)]
        all: bool,
        /// Optional provider override: `github` or `gofile`
        #[arg(long)]
        provider: Option<String>,
        /// Confirm explicit consent for public Gofile link when >10 GB or Gofile selected
        #[arg(long)]
        gofile_consent: bool,
        /// Enqueue and spawn detached background worker instead of blocking
        #[arg(long)]
        detached: bool,
        #[arg(long)]
        json: bool,
    },
    /// Download, verify, extract, and link a remote project bundle onto this machine
    Pull {
        /// Project ID from `projects list`
        project_id: String,
        /// Source OS bundle to pull (e.g. `windows`, `linux`, `macos`; defaults to newest remote OS)
        #[arg(long)]
        source_os: Option<String>,
        /// Target destination folder (required if project is not yet mapped on this OS)
        #[arg(long)]
        dest: Option<PathBuf>,
        /// Overwrite even if local files are newer than the bundle
        #[arg(long)]
        force: bool,
        /// Create a quick backup of overwritten local files before applying
        #[arg(long)]
        backup: bool,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum QueueAction {
    /// Show pending, running, completed, and failed upload jobs
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Cancel a queued/pending job
    Cancel { job_id: String },
    /// Retry a failed/paused job (optionally granting Gofile public-link consent)
    Retry {
        job_id: String,
        #[arg(long)]
        gofile_consent: bool,
        #[arg(long)]
        detached: bool,
    },
}

#[derive(Debug, Subcommand)]
enum WorkerAction {
    /// Drain upload_queue.json under an exclusive lock
    Run {
        #[arg(long)]
        quiet: bool,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let session: AppSessionKind = cli.session.into();

    match cli.command {
        Commands::Pull {
            quiet,
            timeout,
            hook_event,
        } => handle_pull(session, quiet, timeout, hook_event.as_deref()),
        Commands::Push {
            detached,
            quiet,
            timeout,
            hook_event,
            internal_worker,
        } => handle_push(
            session,
            detached,
            quiet,
            timeout,
            hook_event.as_deref(),
            internal_worker,
        ),
        Commands::Sync { quiet, timeout } => handle_sync(session, quiet, timeout),
        Commands::HookStop { quiet } => handle_hook_stop(quiet),
        Commands::SessionEnd { quiet, hook_event } => {
            handle_session_end(quiet, hook_event.as_deref())
        }
        Commands::Projects { action } => match action {
            ProjectsAction::List { json } => handle_projects_list(session, json),
        },
        Commands::Bundle { action } => match action {
            BundleAction::Push {
                project_id,
                all,
                provider,
                gofile_consent,
                detached,
                json,
            } => handle_bundle_push(
                session,
                project_id,
                all,
                provider,
                gofile_consent,
                detached,
                json,
            ),
            BundleAction::Pull {
                project_id,
                source_os,
                dest,
                force,
                backup,
                json,
            } => handle_bundle_pull(session, project_id, source_os, dest, force, backup, json),
        },
        Commands::Queue { action } => match action {
            QueueAction::Status { json } => handle_queue_status(session, json),
            QueueAction::Cancel { job_id } => handle_queue_cancel(session, &job_id),
            QueueAction::Retry {
                job_id,
                gofile_consent,
                detached,
            } => handle_queue_retry(session, &job_id, gofile_consent, detached),
        },
        Commands::Worker { action } => match action {
            WorkerAction::Run { quiet } => handle_worker_run(session, quiet),
        },
        Commands::Login {
            client_id,
            token,
            from_gh,
            install_hooks: should_install_hooks,
        } => handle_login(client_id, token, from_gh, should_install_hooks),
        Commands::Logout => handle_logout(),
        Commands::Status { json } => handle_status(session, json),
        Commands::InstallHooks { cli_path } => handle_install_hooks(cli_path),
        Commands::UninstallHooks => handle_uninstall_hooks(),
        Commands::InstallSkill { cli_path } => handle_install_skill(cli_path),
        Commands::UninstallSkill => handle_uninstall_skill(),
        Commands::UninstallCleanup => handle_uninstall_cleanup(),
        Commands::Doctor { json } => handle_doctor(json),
        Commands::Config => handle_config(),
        Commands::Logs { lines } => handle_logs(lines),
    }
}

fn resolve_token_for_sync(cfg: &agysync_core::SyncConfig) -> Option<String> {
    let store = KeyringSecretStore::default();
    resolve_active_token_or_recover(&store, cfg.auth.github_username.is_some())
}

fn read_hook_stdin_non_tty() -> String {
    if io::stdin().is_terminal() {
        return String::new();
    }
    const MAX_HOOK_STDIN_BYTES: u64 = 1024 * 1024;
    let mut buf = String::new();
    let _ = io::stdin()
        .take(MAX_HOOK_STDIN_BYTES)
        .read_to_string(&mut buf);
    buf
}

fn maybe_spawn_companion_gui(effective: &AppPaths) {
    // Never spawn GUI during automated test suites or when explicitly suppressed.
    if std::env::var("AGYSYNC_NO_COMPANION_GUI")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
    {
        return;
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        // Avoid launching a GUI window on headless Linux / SSH sessions.
        let has_display = std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty())
            || std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
        if !has_display {
            return;
        }
    }

    // Fast non-blocking check: if `agysync-gui` already holds `gui.lock`, nothing to do.
    let _ = fs::create_dir_all(&effective.agysync_dir);
    if let Ok(lock_file) = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(effective.gui_lock_file())
    {
        match lock_file.try_lock_exclusive() {
            Ok(()) => {
                let _ = lock_file.unlock();
            }
            Err(_) => return,
        }
    }

    let Some(gui_bin) = find_companion_gui_binary() else {
        return;
    };

    let mut cmd = Command::new(gui_bin);
    cmd.args(["--minimized", "--companion"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    #[cfg(target_os = "windows")]
    {
        cmd.creation_flags(DETACHED_FLAGS);
    }

    let _ = cmd.spawn();
}

fn find_companion_gui_binary() -> Option<PathBuf> {
    let gui_name = if cfg!(target_os = "windows") {
        "agysync-gui.exe"
    } else {
        "agysync-gui"
    };

    if let Ok(cur) = std::env::current_exe() {
        if let Some(dir) = cur.parent() {
            let sibling = dir.join(gui_name);
            if sibling.is_file() {
                return Some(sibling);
            }
        }
    }

    #[cfg(target_os = "linux")]
    {
        if let Ok(home) = std::env::var("HOME") {
            let local_bin = PathBuf::from(home).join(".local/bin/agysync-gui");
            if local_bin.is_file() {
                return Some(local_bin);
            }
        }
        let usr_bin = PathBuf::from("/usr/bin/agysync-gui");
        if usr_bin.is_file() {
            return Some(usr_bin);
        }
    }

    #[cfg(target_os = "macos")]
    {
        let app_bin = PathBuf::from("/Applications/agysync.app/Contents/MacOS/agysync-gui");
        if app_bin.is_file() {
            return Some(app_bin);
        }
    }

    None
}

fn handle_hook_stop(_quiet: bool) -> ExitCode {
    let stdin_payload = read_hook_stdin_non_tty();
    if let Ok(paths) = AppPaths::detect() {
        let cfg = load_config(&paths).unwrap_or_default();
        let effective = paths.with_config_overrides(&cfg);
        maybe_spawn_companion_gui(&effective);

        // 1. Lightweight tracking of modified workspaces in dirty_projects.json
        if let Ok((marked, fully_idle)) =
            mark_projects_dirty_from_hook_stdin(&effective, &cfg, &stdin_payload)
        {
            if marked > 0 {
                append_log(
                    &effective,
                    "INFO",
                    &format!("Stop hook marked {marked} workspace(s) dirty (fully_idle={fully_idle})"),
                );
            }
            if cfg.transfers.auto_upload_on_close && fully_idle {
                if let Ok(jobs) = enqueue_all_dirty_projects(&effective, &cfg) {
                    if !jobs.is_empty() {
                        if let Ok(exe) = std::env::current_exe() {
                            let _ = spawn_detached_worker(&exe, &effective);
                        }
                    }
                }
            }
        }

        // 2. Existing detached Vault memory push (<50ms)
        let _ = spawn_detached_push(AppSessionKind::Antigravity, 10);
    }

    // Strict protojson contract for Antigravity hooks.
    println!("{{}}");
    ExitCode::SUCCESS
}

fn handle_session_end(quiet: bool, hook_event: Option<&str>) -> ExitCode {
    let res = (|| -> agysync_core::Result<usize> {
        let paths = AppPaths::detect()?;
        let cfg = load_config(&paths)?;
        let effective = paths.with_config_overrides(&cfg);
        let jobs = enqueue_all_dirty_projects(&effective, &cfg)?;
        if !jobs.is_empty() || agysync_core::has_active_uploads(&effective) {
            let exe = std::env::current_exe()?;
            spawn_detached_worker(&exe, &effective)?;
        }
        Ok(jobs.len())
    })();

    match res {
        Ok(count) => {
            if hook_event.is_some() {
                println!("{{}}");
            } else if !quiet {
                println!("SessionEnd enqueued {count} project(s) and launched detached worker.");
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            if let Ok(paths) = AppPaths::detect() {
                append_log(&paths, "ERROR", &format!("SessionEnd error: {e}"));
            }
            if hook_event.is_some() {
                println!("{{}}");
                ExitCode::SUCCESS
            } else if quiet {
                ExitCode::SUCCESS
            } else {
                eprintln!("Error: {e}");
                ExitCode::FAILURE
            }
        }
    }
}

fn discover_session_projects(
    effective: &AppPaths,
    cfg: &agysync_core::SyncConfig,
    transfers: &agysync_core::TransfersManifest,
    opts: &ProjectDiscoveryOptions,
) -> agysync_core::Result<Vec<agysync_core::DiscoveredProject>> {
    match effective.session {
        AppSessionKind::Antigravity => discover_projects(effective, cfg, Some(transfers), opts),
        AppSessionKind::OpenCode => {
            discover_opencode_projects(effective, cfg, Some(transfers), opts)
        }
    }
}

fn handle_projects_list(session: AppSessionKind, as_json: bool) -> ExitCode {
    let res = (|| -> agysync_core::Result<()> {
        let paths = AppPaths::detect()?;
        let cfg = load_config(&paths)?;
        let effective = paths.for_session(session).with_config_overrides(&cfg);
        let transfers = load_transfers_manifest(&effective)?;
        let dirty = load_dirty_projects(&effective)?;
        let opts = ProjectDiscoveryOptions {
            current_os: Some(OsKind::current().as_str().to_string()),
            extra_excludes: cfg.transfers.extra_bundle_excludes.clone(),
        };
        let projects = discover_session_projects(&effective, &cfg, &transfers, &opts)?;

        if as_json {
            let payload = serde_json::json!({
                "session": session,
                "current_os": OsKind::current().as_str(),
                "projects": projects,
                "remote_bundles": transfers.bundles,
                "dirty_projects": dirty.projects,
            });
            println!("{}", serde_json::to_string_pretty(&payload)?);
        } else {
            println!("Local projects ({}):", projects.len());
            for p in &projects {
                println!(
                    "  {} | {} | {} | {:.2} MB | {}",
                    p.project_id,
                    p.name,
                    p.local_path.display(),
                    p.estimated_source_bytes as f64 / (1024.0 * 1024.0),
                    if p.has_local_changes { "modified" } else { "up-to-date" }
                );
            }
            println!("\nRemote bundles ({}):", transfers.bundles.len());
            for (k, b) in &transfers.bundles {
                println!(
                    "  {} | {} | {:?} | {:.2} MB | {}",
                    k,
                    b.project_name,
                    b.provider,
                    b.total_size_bytes as f64 / (1024.0 * 1024.0),
                    b.created_at.to_rfc3339()
                );
            }
        }
        Ok(())
    })();

    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("Error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn handle_bundle_push(
    session: AppSessionKind,
    project_id: Option<String>,
    all: bool,
    provider: Option<String>,
    gofile_consent: bool,
    detached: bool,
    as_json: bool,
) -> ExitCode {
    let preferred_provider = match provider.as_deref() {
        Some("github") | Some("github_release") => Some(BundleProviderKind::GithubRelease),
        Some("gofile") => Some(BundleProviderKind::Gofile),
        None => None,
        Some(other) => {
            eprintln!("Unknown provider '{other}' (use 'github' or 'gofile')");
            return ExitCode::FAILURE;
        }
    };

    let res = (|| -> agysync_core::Result<()> {
        let paths = AppPaths::detect()?;
        let cfg = load_config(&paths)?;
        let effective = paths.for_session(session).with_config_overrides(&cfg);
        let transfers = load_transfers_manifest(&effective)?;
        let opts = ProjectDiscoveryOptions {
            current_os: Some(OsKind::current().as_str().to_string()),
            extra_excludes: cfg.transfers.extra_bundle_excludes.clone(),
        };
        let projects = discover_session_projects(&effective, &cfg, &transfers, &opts)?;

        let selected: Vec<_> = if all {
            projects
                .into_iter()
                .filter(|p| p.has_local_changes)
                .collect()
        } else if let Some(target) = project_id {
            projects
                .into_iter()
                .filter(|p| {
                    p.project_id == target
                        || p.name.eq_ignore_ascii_case(&target)
                        || p.alias
                            .as_deref()
                            .map(|a| a.eq_ignore_ascii_case(&target))
                            .unwrap_or(false)
                })
                .collect()
        } else {
            return Err(agysync_core::AgySyncError::Config(
                "Provide <project_id> or pass --all".to_string(),
            ));
        };

        if selected.is_empty() {
            if as_json {
                println!("{}", serde_json::json!({ "enqueued": [], "message": "No matching modified projects" }));
            } else {
                println!("No matching modified projects to bundle.");
            }
            return Ok(());
        }

        let mut jobs = Vec::new();
        for proj in &selected {
            jobs.push(enqueue_project_upload(
                &effective,
                proj,
                preferred_provider,
                gofile_consent,
            )?);
        }

        if detached {
            let exe = std::env::current_exe()?;
            spawn_detached_worker(&exe, &effective)?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&serde_json::json!({
                    "detached": true,
                    "jobs": jobs,
                }))?);
            } else {
                println!("Enqueued {} job(s) and launched detached worker.", jobs.len());
            }
            return Ok(());
        }

        let token = resolve_token_for_sync(&cfg);
        let endpoints = WorkerEndpoints::from_env();
        let summary = process_upload_queue(&effective, &cfg, token.as_deref(), &endpoints, &SystemClock)?;
        let updated_queue = load_upload_queue(&effective)?;

        if as_json {
            println!("{}", serde_json::to_string_pretty(&serde_json::json!({
                "processed": summary.processed,
                "succeeded": summary.succeeded,
                "awaiting_consent": summary.awaiting_consent,
                "failed": summary.failed,
                "jobs": updated_queue.jobs,
            }))?);
        } else {
            println!(
                "Bundle push finished: succeeded={}, awaiting_gofile_consent={}, failed={}",
                summary.succeeded, summary.awaiting_consent, summary.failed
            );
        }
        if summary.failed > 0 {
            return Err(agysync_core::AgySyncError::Transfer(format!(
                "{} upload job(s) failed",
                summary.failed
            )));
        }
        Ok(())
    })();

    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("Error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn handle_bundle_pull(
    session: AppSessionKind,
    project_id: String,
    source_os: Option<String>,
    dest: Option<PathBuf>,
    force: bool,
    backup: bool,
    as_json: bool,
) -> ExitCode {
    let res = (|| -> agysync_core::Result<()> {
        let paths = AppPaths::detect()?;
        let mut cfg = load_config(&paths)?;
        let effective = paths.for_session(session).with_config_overrides(&cfg);
        let transfers = load_transfers_manifest(&effective)?;

        let bundle: BundleRecord = if let Some(os_name) = source_os {
            let key = BundleRecord::retention_key(&project_id, &os_name);
            transfers.bundles.get(&key).cloned().ok_or_else(|| {
                agysync_core::AgySyncError::Transfer(format!("Bundle '{key}' not found in transfers.json"))
            })?
        } else {
            transfers
                .bundles
                .values()
                .filter(|b| b.project_id == project_id)
                .max_by_key(|b| b.created_at)
                .cloned()
                .ok_or_else(|| {
                    agysync_core::AgySyncError::Transfer(format!(
                        "No remote bundle found for project '{project_id}'"
                    ))
                })?
        };

        let target_dest = dest
            .or_else(|| {
                cfg.workspaces
                    .iter()
                    .find(|w| w.project_id.as_deref() == Some(bundle.project_id.as_str()))
                    .map(|w| w.local_path.clone())
            })
            .ok_or_else(|| {
                agysync_core::AgySyncError::Config(format!(
                    "Project '{}' is not mapped on this OS yet; pass --dest <folder>",
                    bundle.project_id
                ))
            })?;

        let token = resolve_token_for_sync(&cfg);
        let endpoints = WorkerEndpoints::from_env();
        let gh = match (&endpoints.github_api_base, &endpoints.github_upload_base) {
            (Some(api), Some(up)) => GitHubReleasesClient::with_endpoints(api, up)?,
            (Some(api), None) => GitHubReleasesClient::with_endpoints(api, api)?,
            _ => GitHubReleasesClient::new()?,
        };
        let gf = match &endpoints.gofile_api_base {
            Some(api) => GofileClient::with_endpoints(api, endpoints.gofile_upload_url.clone())?,
            None => GofileClient::new()?,
        };

        fs::create_dir_all(effective.staging_dir())?;
        let dl_tmp = TempDir::new_in(effective.staging_dir())?;

        let parts = match download_bundle_to_dir(
            &cfg,
            &bundle,
            dl_tmp.path(),
            token.as_deref(),
            &gh,
            &gf,
        )? {
            BundleDownloadResult::ReadyParts(p) => p,
            BundleDownloadResult::NeedsBrowserFallback(GofileDownloadOutcome::ManualBrowserFallback {
                download_page,
                expected_filename,
                reason,
            }) => {
                if as_json {
                    println!("{}", serde_json::to_string_pretty(&serde_json::json!({
                        "status": "manual_browser_fallback",
                        "download_page": download_page,
                        "expected_filename": expected_filename,
                        "reason": reason,
                    }))?);
                } else {
                    println!("Open in browser to download {expected_filename}: {download_page} ({reason})");
                }
                return Ok(());
            }
            BundleDownloadResult::NeedsBrowserFallback(GofileDownloadOutcome::Downloaded(p)) => {
                vec![(p, None)]
            }
        };

        let outcome = extract_and_link_project(
            &paths,
            &mut cfg,
            &bundle,
            parts,
            &target_dest,
            &ExtractOptions {
                force_overwrite: force,
                create_backup: backup,
                target_os: Some(OsKind::current()),
            },
        )?;

        if as_json {
            println!("{}", serde_json::to_string_pretty(&outcome)?);
        } else {
            match outcome {
                ExtractOutcome::NeedsConfirmation { newer_files, dest_dir } => {
                    println!(
                        "Confirmation required: {} local file(s) in {} are newer than bundle. Re-run with --force [--backup].",
                        newer_files.len(),
                        dest_dir.display()
                    );
                }
                ExtractOutcome::Extracted {
                    dest_dir,
                    files_applied,
                    rewritten_memory_files,
                    ..
                } => {
                    println!(
                        "Restored {} files into {} (rewrote {} Antigravity memory file(s)).",
                        files_applied,
                        dest_dir.display(),
                        rewritten_memory_files
                    );
                }
            }
        }
        Ok(())
    })();

    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("Error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn handle_queue_status(session: AppSessionKind, as_json: bool) -> ExitCode {
    let res = (|| -> agysync_core::Result<()> {
        let paths = AppPaths::detect()?;
        let cfg = load_config(&paths)?;
        let effective = paths.for_session(session).with_config_overrides(&cfg);
        let queue = load_upload_queue(&effective)?;
        let dirty = load_dirty_projects(&effective)?;

        if as_json {
            println!("{}", serde_json::to_string_pretty(&serde_json::json!({
                "session": session,
                "active_uploads": agysync_core::has_active_uploads(&effective),
                "jobs": queue.jobs,
                "dirty_projects": dirty.projects,
            }))?);
        } else {
            println!("Upload queue jobs ({}):", queue.jobs.len());
            for j in &queue.jobs {
                println!(
                    "  {} | {} | {:?} | {}/{} bytes | parts {}/{}",
                    j.job_id,
                    j.project_name,
                    j.status,
                    j.bytes_processed,
                    j.total_bytes,
                    j.parts_uploaded,
                    j.total_parts
                );
            }
        }
        Ok(())
    })();

    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("Error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn handle_queue_cancel(session: AppSessionKind, job_id: &str) -> ExitCode {
    let res = AppPaths::detect().and_then(|p| {
        let cfg = load_config(&p).unwrap_or_default();
        let effective = p.for_session(session).with_config_overrides(&cfg);
        cancel_upload_job(&effective, job_id)
    });
    match res {
        Ok(true) => {
            println!("Canceled job {job_id}.");
            ExitCode::SUCCESS
        }
        Ok(false) => {
            println!("Job {job_id} was not pending/cancelable.");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("Error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn handle_queue_retry(
    session: AppSessionKind,
    job_id: &str,
    gofile_consent: bool,
    detached: bool,
) -> ExitCode {
    let res = (|| -> agysync_core::Result<()> {
        let paths = AppPaths::detect()?;
        let cfg = load_config(&paths)?;
        let effective = paths.for_session(session).with_config_overrides(&cfg);
        if gofile_consent {
            grant_gofile_consent_and_retry(&effective, job_id)?;
        } else {
            retry_upload_job(&effective, job_id)?;
        }
        if detached {
            let exe = std::env::current_exe()?;
            spawn_detached_worker(&exe, &effective)?;
        } else {
            let token = resolve_token_for_sync(&cfg);
            let endpoints = WorkerEndpoints::from_env();
            let summary =
                process_upload_queue(&effective, &cfg, token.as_deref(), &endpoints, &SystemClock)?;
            if summary.failed > 0 {
                return Err(agysync_core::AgySyncError::Transfer(format!(
                    "{} upload job(s) failed",
                    summary.failed
                )));
            }
        }
        Ok(())
    })();

    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("Error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn handle_worker_run(session: AppSessionKind, quiet: bool) -> ExitCode {
    let res = (|| -> agysync_core::Result<()> {
        let paths = AppPaths::detect()?;
        let cfg = load_config(&paths)?;
        let effective = paths.for_session(session).with_config_overrides(&cfg);
        let token = resolve_token_for_sync(&cfg);
        let endpoints = WorkerEndpoints::from_env();
        let summary =
            process_upload_queue(&effective, &cfg, token.as_deref(), &endpoints, &SystemClock)?;
        if !quiet {
            println!(
                "Worker ({}) finished: processed={}, succeeded={}, awaiting_consent={}, failed={}",
                session.as_str(),
                summary.processed,
                summary.succeeded,
                summary.awaiting_consent,
                summary.failed
            );
        }
        Ok(())
    })();

    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            if let Ok(paths) = AppPaths::detect() {
                append_log(&paths, "ERROR", &format!("Worker error: {e}"));
            }
            if quiet {
                ExitCode::SUCCESS
            } else {
                eprintln!("Error: {e}");
                ExitCode::FAILURE
            }
        }
    }
}

fn handle_pull(
    session: AppSessionKind,
    quiet: bool,
    timeout: u64,
    hook_event: Option<&str>,
) -> ExitCode {
    let silent_exit_zero = quiet || hook_event.is_some();
    let res = (|| -> agysync_core::Result<agysync_core::SyncReport> {
        let paths = AppPaths::detect()?;
        let cfg = load_config(&paths)?;
        if hook_event.is_some() {
            let effective = paths.with_config_overrides(&cfg);
            maybe_spawn_companion_gui(&effective);
        }
        let token = resolve_token_for_sync(&cfg);
        match session {
            AppSessionKind::Antigravity => SyncOrchestrator::pull(
                &paths,
                &cfg,
                OsKind::current(),
                token.as_deref(),
                Duration::from_secs(timeout),
                &SystemClock,
            ),
            AppSessionKind::OpenCode => OpenCodeSyncOrchestrator::pull(
                &paths,
                &cfg,
                OsKind::current(),
                token.as_deref(),
                Duration::from_secs(timeout),
                &SystemClock,
            ),
        }
    })();

    match res {
        Ok(report) => {
            if hook_event.is_some() {
                println!("{{}}");
            } else if !quiet {
                println!(
                    "Pull complete: copied={}, updated={}, deleted={}, conflicts={}, pending_push={}",
                    report.copied,
                    report.updated,
                    report.deleted,
                    report.conflicts.len(),
                    report.pending_remote_push
                );
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            if let Ok(paths) = AppPaths::detect() {
                append_log(&paths, "ERROR", &format!("CLI pull error: {e}"));
            }
            if hook_event.is_some() {
                println!("{{}}");
                ExitCode::SUCCESS
            } else if silent_exit_zero {
                ExitCode::SUCCESS
            } else {
                eprintln!("Error: {e}");
                ExitCode::FAILURE
            }
        }
    }
}

fn handle_push(
    session: AppSessionKind,
    detached: bool,
    quiet: bool,
    timeout: u64,
    hook_event: Option<&str>,
    internal_worker: bool,
) -> ExitCode {
    if detached && !internal_worker {
        if let Err(e) = spawn_detached_push(session, timeout) {
            if let Ok(paths) = AppPaths::detect() {
                append_log(&paths, "ERROR", &format!("Failed to spawn detached push: {e}"));
            }
            if hook_event.is_none() && !quiet {
                eprintln!("Error spawning detached worker: {e}");
                return ExitCode::FAILURE;
            }
        }
        if hook_event.is_some() {
            println!("{{}}");
        }
        return ExitCode::SUCCESS;
    }

    let silent_exit_zero = quiet || hook_event.is_some() || internal_worker;
    let res = (|| -> agysync_core::Result<agysync_core::SyncReport> {
        let paths = AppPaths::detect()?;
        let cfg = load_config(&paths)?;
        let token = resolve_token_for_sync(&cfg);
        match session {
            AppSessionKind::Antigravity => SyncOrchestrator::push(
                &paths,
                &cfg,
                OsKind::current(),
                token.as_deref(),
                Duration::from_secs(timeout),
                &SystemClock,
            ),
            AppSessionKind::OpenCode => OpenCodeSyncOrchestrator::push(
                &paths,
                &cfg,
                OsKind::current(),
                token.as_deref(),
                Duration::from_secs(timeout),
                &SystemClock,
                "cli-push",
            ),
        }
    })();

    match res {
        Ok(report) => {
            if hook_event.is_some() {
                println!("{{}}");
            } else if !quiet && !internal_worker {
                println!(
                    "Push complete: copied={}, updated={}, deleted={}, redacted={}, pending_push={}",
                    report.copied,
                    report.updated,
                    report.deleted,
                    report.redacted_files,
                    report.pending_remote_push
                );
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            if let Ok(paths) = AppPaths::detect() {
                append_log(&paths, "ERROR", &format!("CLI push error: {e}"));
            }
            if hook_event.is_some() {
                println!("{{}}");
                ExitCode::SUCCESS
            } else if silent_exit_zero {
                ExitCode::SUCCESS
            } else {
                eprintln!("Error: {e}");
                ExitCode::FAILURE
            }
        }
    }
}

fn spawn_detached_push(session: AppSessionKind, timeout: u64) -> std::io::Result<()> {
    let exe = std::env::current_exe()?;
    let mut cmd = Command::new(exe);
    cmd.args([
        "--session",
        session.as_str(),
        "push",
        "--quiet",
        "--internal-worker",
        "--timeout",
        &timeout.to_string(),
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null());

    #[cfg(target_os = "windows")]
    {
        cmd.creation_flags(DETACHED_FLAGS);
    }

    let _child = cmd.spawn()?;
    Ok(())
}

fn handle_sync(session: AppSessionKind, quiet: bool, timeout: u64) -> ExitCode {
    let res = (|| -> agysync_core::Result<agysync_core::SyncReport> {
        let paths = AppPaths::detect()?;
        let cfg = load_config(&paths)?;
        let token = resolve_token_for_sync(&cfg);
        match session {
            AppSessionKind::Antigravity => SyncOrchestrator::sync_now(
                &paths,
                &cfg,
                OsKind::current(),
                token.as_deref(),
                Duration::from_secs(timeout),
                &SystemClock,
            ),
            AppSessionKind::OpenCode => OpenCodeSyncOrchestrator::sync_now(
                &paths,
                &cfg,
                OsKind::current(),
                token.as_deref(),
                Duration::from_secs(timeout),
                &SystemClock,
                "cli-sync",
            ),
        }
    })();

    match res {
        Ok(report) => {
            if !quiet {
                println!(
                    "Sync complete: copied={}, updated={}, deleted={}, conflicts={}, pending_push={}",
                    report.copied,
                    report.updated,
                    report.deleted,
                    report.conflicts.len(),
                    report.pending_remote_push
                );
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            if let Ok(paths) = AppPaths::detect() {
                append_log(&paths, "ERROR", &format!("CLI sync error: {e}"));
            }
            if quiet {
                ExitCode::SUCCESS
            } else {
                eprintln!("Error: {e}");
                ExitCode::FAILURE
            }
        }
    }
}

fn handle_login(
    client_id_override: Option<String>,
    token_arg: Option<String>,
    from_gh: bool,
    should_install_hooks: bool,
) -> ExitCode {
    let res = (|| -> agysync_core::Result<()> {
        let paths = AppPaths::detect()?;
        let mut cfg = load_config(&paths)?;
        if let Some(cid) = client_id_override {
            cfg.auth.github_client_id = Some(cid);
        }

        let client = GitHubAuthClient::new()?;
        let store = KeyringSecretStore::default();

        let token = if let Some(tok) = token_arg {
            tok
        } else if from_gh {
            let out = Command::new("gh")
                .args(["auth", "token"])
                .output()
                .map_err(|e| {
                    agysync_core::AgySyncError::Auth(format!(
                        "Failed to execute `gh auth token`: {e}"
                    ))
                })?;
            if !out.status.success() {
                return Err(agysync_core::AgySyncError::Auth(
                    "GitHub CLI is not authenticated. Run `gh auth login` first or use OAuth Device Flow."
                        .to_string(),
                ));
            }
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        } else {
            let client_id = resolve_github_client_id(&cfg.auth)
                .unwrap_or_else(|_| FALLBACK_PUBLIC_GITHUB_CLIENT_ID.to_string());
            let device = client.start_device_flow(&client_id)?;
            println!("Open this URL in your browser: {}", device.verification_uri);
            println!("Enter one-time code:           {}", device.user_code);
            println!("Waiting for GitHub authorization...");
            client.wait_for_device_token(&client_id, &device)?
        };

        let repo = complete_github_setup(&paths, &mut cfg, &client, &store, &token)?;
        println!(
            "Connected as @{} -> {} ({})",
            repo.owner,
            repo.clone_url,
            if repo.created {
                "created private repo"
            } else {
                "existing repo"
            }
        );

        if should_install_hooks {
            let effective = paths.with_config_overrides(&cfg);
            let bin = std::env::current_exe()?;
            install_hooks(&effective, &bin)?;
            install_skill(&effective, &bin)?;
            println!(
                "Installed lifecycle hooks ({}) and global Skill ({}).",
                effective.hooks_file().display(),
                effective.skill_file().display()
            );
        }
        Ok(())
    })();

    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("Error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn handle_logout() -> ExitCode {
    let store = KeyringSecretStore::default();
    let token_res = store.delete_token();
    if let Ok(paths) = AppPaths::detect() {
        let _ = agysync_core::config::update_config(&paths, |cfg| {
            cfg.auth.github_username = None;
            cfg.auth.github_avatar_url = None;
        });
    }
    match token_res {
        Ok(()) => {
            println!("Removed GitHub token from OS keyring and cleared saved session.");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("Error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn handle_uninstall_cleanup() -> ExitCode {
    if let Ok(paths) = AppPaths::detect() {
        let cfg = load_config(&paths).unwrap_or_default();
        for sess in [AppSessionKind::Antigravity, AppSessionKind::OpenCode] {
            let effective = paths.for_session(sess).with_config_overrides(&cfg);
            if sess == AppSessionKind::Antigravity {
                let _ = uninstall_hooks(&effective);
                let _ = uninstall_skill(&effective);
            }
            if agysync_core::queue::is_worker_running(&effective) {
                eprintln!(
                    "Warning: upload worker for {} is still active; skipping queue/staging cleanup.",
                    sess.as_str()
                );
                continue;
            }
            let _ = fs::remove_file(effective.upload_queue_file());
            let _ = fs::remove_file(effective.dirty_projects_file());
            let staging = effective.staging_dir();
            if let Ok(meta) = fs::symlink_metadata(&staging) {
                if meta.file_type().is_symlink() {
                    let _ = fs::remove_file(&staging).or_else(|_| fs::remove_dir(&staging));
                } else if meta.is_dir() {
                    let _ = fs::remove_dir_all(&staging);
                }
            }
        }
    }
    let store = KeyringSecretStore::default();
    let _ = store.delete_token();
    println!("agysync uninstall cleanup finished (Antigravity & OpenCode user data untouched).");
    ExitCode::SUCCESS
}

fn handle_status(session: AppSessionKind, as_json: bool) -> ExitCode {
    let res = (|| -> agysync_core::Result<()> {
        let paths = AppPaths::detect()?;
        let cfg = load_config(&paths)?;
        let effective = paths.for_session(session).with_config_overrides(&cfg);
        let state = load_state(&effective)?;
        let git = GitEngine::new(&effective.vault_dir);
        let commits = git.recent_commits(10).unwrap_or_default();
        let hooks = are_hooks_installed(&effective).unwrap_or(false);
        let skill = is_skill_installed(&effective);
        let opencode_ready = is_opencode_detected(&effective);
        let has_token = resolve_token_for_sync(&cfg).is_some();
        let queue = load_upload_queue(&effective).unwrap_or_default();

        if as_json {
            let payload = serde_json::json!({
                "session": session,
                "branch": cfg.branch_for(session),
                "opencode_detected": opencode_ready,
                "health": state.health,
                "paused": cfg.paused,
                "authenticated": has_token,
                "github_username": cfg.auth.github_username,
                "remote_url": cfg.git.remote_url,
                "hooks_installed": hooks,
                "skill_installed": skill,
                "last_sync_at": state.last_sync_at,
                "pending_remote_push": state.pending_remote_push,
                "tracked_files": state.manifest.len(),
                "conflicts": state.conflicts,
                "active_uploads": agysync_core::has_active_uploads(&effective),
                "upload_jobs_count": queue.jobs.len(),
                "recent_commits": commits,
            });
            println!("{}", serde_json::to_string_pretty(&payload)?);
        } else {
            println!("Health:          {:?}", state.health);
            println!("Authenticated:   {}", has_token);
            if let Some(u) = &cfg.auth.github_username {
                println!("GitHub user:     @{u}");
            }
            println!("Paused:          {}", cfg.paused);
            println!("Hooks installed: {}", hooks);
            println!("Skill installed: {}", skill);
            println!("Tracked files:   {}", state.manifest.len());
            println!("Pending push:    {}", state.pending_remote_push);
            println!("Upload jobs:     {}", queue.jobs.len());
            println!(
                "Conflicts:       {}",
                state.conflicts.iter().filter(|c| !c.resolved).count()
            );
            if let Some(ts) = state.last_sync_at {
                println!("Last sync:       {}", ts.to_rfc3339());
            }
        }
        Ok(())
    })();

    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("Error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn handle_install_hooks(cli_path: Option<PathBuf>) -> ExitCode {
    let res = (|| -> agysync_core::Result<(PathBuf, PathBuf)> {
        let paths = AppPaths::detect()?;
        let cfg = load_config(&paths)?;
        let effective = paths.with_config_overrides(&cfg);
        let bin = match cli_path {
            Some(p) => p,
            None => std::env::current_exe()?,
        };
        install_hooks(&effective, &bin)?;
        install_skill(&effective, &bin)?;
        Ok((effective.hooks_file(), effective.skill_file()))
    })();

    match res {
        Ok((hooks_path, skill_path)) => {
            println!(
                "Installed agysync hooks ({}) and Skill ({}).",
                hooks_path.display(),
                skill_path.display()
            );
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("Error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn handle_uninstall_hooks() -> ExitCode {
    let res = (|| -> agysync_core::Result<bool> {
        let paths = AppPaths::detect()?;
        let cfg = load_config(&paths)?;
        let effective = paths.with_config_overrides(&cfg);
        uninstall_hooks(&effective)
    })();

    match res {
        Ok(true) => {
            println!("Removed agysync hooks cleanly.");
            ExitCode::SUCCESS
        }
        Ok(false) => {
            println!("No agysync hooks were installed.");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("Error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn handle_install_skill(cli_path: Option<PathBuf>) -> ExitCode {
    let res = (|| -> agysync_core::Result<PathBuf> {
        let paths = AppPaths::detect()?;
        let cfg = load_config(&paths)?;
        let effective = paths.with_config_overrides(&cfg);
        let bin = match cli_path {
            Some(p) => p,
            None => std::env::current_exe()?,
        };
        install_skill(&effective, &bin)?;
        Ok(effective.skill_file())
    })();

    match res {
        Ok(p) => {
            println!("Installed agysync Skill at {}", p.display());
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("Error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn handle_uninstall_skill() -> ExitCode {
    let res = (|| -> agysync_core::Result<bool> {
        let paths = AppPaths::detect()?;
        let cfg = load_config(&paths)?;
        let effective = paths.with_config_overrides(&cfg);
        uninstall_skill(&effective)
    })();

    match res {
        Ok(true) => {
            println!("Removed agysync Skill cleanly.");
            ExitCode::SUCCESS
        }
        Ok(false) => {
            println!("agysync Skill was not installed.");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("Error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn handle_doctor(as_json: bool) -> ExitCode {
    match AppPaths::detect() {
        Ok(paths) => {
            let report = run_doctor(&paths);
            if as_json {
                println!("{}", serde_json::to_string_pretty(&report).unwrap());
            } else {
                for check in &report.checks {
                    let badge = if check.ok { "OK" } else { "WARN" };
                    println!("[{badge:4}] {:20} {}", check.name, check.detail);
                }
            }
            if report.healthy {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Err(e) => {
            eprintln!("Error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn handle_config() -> ExitCode {
    match AppPaths::detect().and_then(|p| Ok((load_config(&p)?, p))) {
        Ok((cfg, paths)) => {
            let payload = serde_json::json!({
                "home_dir": paths.home_dir,
                "gemini_dir": paths.gemini_dir,
                "vault_dir": paths.vault_dir,
                "config": cfg,
            });
            println!("{}", serde_json::to_string_pretty(&payload).unwrap());
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("Error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn handle_logs(max_lines: usize) -> ExitCode {
    match AppPaths::detect() {
        Ok(paths) => {
            println!("Log file: {}", paths.log_file.display());
            let lines = read_log_tail(&paths, max_lines);
            if lines.is_empty() {
                println!("(no log entries yet)");
            } else {
                for line in lines {
                    println!("{line}");
                }
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("Error: {e}");
            ExitCode::FAILURE
        }
    }
}
