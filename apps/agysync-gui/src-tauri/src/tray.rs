use agysync_core::auth::{resolve_active_token_or_recover, KeyringSecretStore};
use agysync_core::config::{load_config, save_config, AppPaths};
use agysync_core::manifest::load_state;
use agysync_core::models::{OsKind, TrayHealth, UploadJobStatus};
use agysync_core::queue::{
    has_active_uploads, is_worker_running, load_upload_queue, process_upload_queue_with_callback,
    recover_orphaned_jobs, WorkerEndpoints,
};
use agysync_core::sync_orchestrator::SyncOrchestrator;
use agysync_core::vault_sync::SystemClock;
use std::fs;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tauri::image::Image;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager};

#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub const TRAY_ID: &str = "agysync-tray";

static EXIT_AFTER_UPLOADS_REQUESTED: AtomicBool = AtomicBool::new(false);

pub fn setup_tray(
    app: &AppHandle,
    initial_health: TrayHealth,
    companion_mode: bool,
) -> tauri::Result<()> {
    let sync_now = MenuItem::with_id(app, "sync_now", "Sincronizar ahora", true, None::<&str>)?;
    let open_panel = MenuItem::with_id(app, "open_panel", "Abrir panel", true, None::<&str>)?;
    let open_projects = MenuItem::with_id(
        app,
        "open_projects",
        "Proyectos y transferencias",
        true,
        None::<&str>,
    )?;
    let view_history = MenuItem::with_id(
        app,
        "view_history",
        "Ver últimos cambios",
        true,
        None::<&str>,
    )?;
    let pause_resume = MenuItem::with_id(
        app,
        "toggle_pause",
        if initial_health == TrayHealth::Paused {
            "Reanudar sincronización"
        } else {
            "Pausar sincronización"
        },
        true,
        None::<&str>,
    )?;
    let sep = PredefinedMenuItem::separator(app)?;
    let quit = MenuItem::with_id(app, "quit", "Salir", true, None::<&str>)?;

    let menu = Menu::with_items(
        app,
        &[
            &sync_now,
            &open_panel,
            &open_projects,
            &view_history,
            &pause_resume,
            &sep,
            &quit,
        ],
    )?;

    let icon = build_status_icon(initial_health);
    let tooltip = tooltip_for_health(initial_health);

    TrayIconBuilder::with_id(TRAY_ID)
        .icon(icon)
        .tooltip(tooltip)
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_main_window(tray.app_handle(), None);
            }
        })
        .on_menu_event(|app, event| match event.id().as_ref() {
            "open_panel" => show_main_window(app, Some("overview")),
            "open_projects" => show_main_window(app, Some("projects")),
            "view_history" => show_main_window(app, Some("history")),
            "sync_now" => {
                let handle = app.clone();
                std::thread::spawn(move || {
                    update_tray_health(&handle, TrayHealth::Syncing);
                    let res = (|| -> agysync_core::Result<TrayHealth> {
                        let paths = AppPaths::detect()?;
                        let cfg = load_config(&paths)?;
                        let store = KeyringSecretStore::default();
                        let token = resolve_active_token_or_recover(
                            &store,
                            cfg.auth.github_username.is_some(),
                        );
                        let rep = SyncOrchestrator::sync_now(
                            &paths,
                            &cfg,
                            OsKind::current(),
                            token.as_deref(),
                            Duration::from_secs(10),
                            &SystemClock,
                        )?;
                        Ok(if !rep.conflicts.is_empty() {
                            TrayHealth::ConflictOrError
                        } else if rep.pending_remote_push {
                            TrayHealth::OfflineQueued
                        } else {
                            TrayHealth::Synced
                        })
                    })();
                    let health = res.unwrap_or(TrayHealth::ConflictOrError);
                    update_tray_health(&handle, health);
                    let _ = handle.emit("agysync:refresh", ());
                });
            }
            "toggle_pause" => {
                if let Ok(paths) = AppPaths::detect() {
                    if let Ok(mut cfg) = load_config(&paths) {
                        cfg.paused = !cfg.paused;
                        let _ = save_config(&paths, &cfg);
                        update_tray_health(
                            app,
                            if cfg.paused {
                                TrayHealth::Paused
                            } else {
                                TrayHealth::Synced
                            },
                        );
                        let _ = app.emit("agysync:refresh", ());
                    }
                }
            }
            "quit" => {
                if let Ok(paths) = AppPaths::detect() {
                    if let Ok(cfg) = load_config(&paths) {
                        let eff = paths.with_config_overrides(&cfg);
                        if has_active_uploads(&eff) && cfg.transfers.auto_exit_after_uploads {
                            EXIT_AFTER_UPLOADS_REQUESTED.store(true, Ordering::SeqCst);
                            update_tray_with_tooltip(
                                app,
                                TrayHealth::Syncing,
                                "agysync — Esperando fin de subidas para cerrar automáticamente...",
                            );
                            return;
                        }
                    }
                }
                app.exit(0);
            }
            _ => {}
        })
        .build(app)?;

    spawn_upload_queue_monitor(app.clone(), companion_mode);
    Ok(())
}

pub fn update_tray_health(app: &AppHandle, health: TrayHealth) {
    update_tray_with_tooltip(app, health, tooltip_for_health(health));
}

pub fn update_tray_with_tooltip(app: &AppHandle, health: TrayHealth, tooltip: &str) {
    if let Some(tray) = app.tray_by_id(TRAY_ID) {
        let _ = tray.set_icon(Some(build_status_icon(health)));
        let _ = tray.set_tooltip(Some(tooltip));
    }
}

/// Drain `~/.agysync/upload_queue.json` directly inside a background thread of the GUI process
/// (avoiding external CLI worker spawn overhead and delivering zero-latency live progress events
/// to the Svelte UI). Coordinates safely with CLI hooks via `worker.lock`.
pub fn ensure_in_process_upload_worker(app: &AppHandle) {
    let Ok(paths) = AppPaths::detect() else {
        return;
    };
    let Ok(cfg) = load_config(&paths) else {
        return;
    };
    let eff = paths.with_config_overrides(&cfg);
    if is_worker_running(&eff) {
        return;
    }

    let handle = app.clone();
    std::thread::spawn(move || {
        let Ok(paths) = AppPaths::detect() else {
            return;
        };
        let Ok(cfg) = load_config(&paths) else {
            return;
        };
        let store = KeyringSecretStore::default();
        let token = resolve_active_token_or_recover(&store, cfg.auth.github_username.is_some());
        let endpoints = WorkerEndpoints::from_env();
        let emit_handle = handle.clone();
        let _ = process_upload_queue_with_callback(
            &paths,
            &cfg,
            token.as_deref(),
            &endpoints,
            &SystemClock,
            Some(&move |queue| {
                let _ = emit_handle.emit("agysync:queue-update", queue);
            }),
        );
        let _ = handle.emit("agysync:refresh", ());
    });
}

/// Persistent background monitor that reflects detached upload worker progress in the System Tray,
/// emits live `agysync:queue-update` events to the Svelte UI, reveals the window on single-instance
/// wakeup flags, and honors companion auto-exit alongside Antigravity once uploads drain.
fn spawn_upload_queue_monitor(app: AppHandle, companion_mode: bool) {
    std::thread::spawn(move || {
        let mut was_uploading = false;
        let mut last_signature = String::new();
        let mut last_done_count: usize = 0;
        let started_at = Instant::now();
        let mut last_companion_check = Instant::now();
        let mut saw_antigravity_alive = false;

        loop {
            let sleep_ms = if was_uploading { 350 } else { 1500 };
            std::thread::sleep(Duration::from_millis(sleep_ms));

            let Ok(paths) = AppPaths::detect() else {
                continue;
            };

            // Honor single-instance window reveal signal from a secondary launch.
            let show_flag = paths.gui_show_flag_file();
            if show_flag.is_file() {
                let _ = fs::remove_file(&show_flag);
                show_main_window(&app, None);
            }

            let Ok(cfg) = load_config(&paths) else {
                continue;
            };
            let eff = paths.with_config_overrides(&cfg);
            let _ = recover_orphaned_jobs(&eff);
            let Ok(queue) = load_upload_queue(&eff) else {
                continue;
            };

            let has_pending = queue
                .jobs
                .iter()
                .any(|j| j.status == UploadJobStatus::Pending);
            if has_pending && !is_worker_running(&eff) {
                ensure_in_process_upload_worker(&app);
            }

            let active_jobs: Vec<_> = queue
                .jobs
                .iter()
                .filter(|j| j.status.is_active())
                .collect();

            let signature = queue
                .jobs
                .iter()
                .map(|j| {
                    format!(
                        "{}:{:?}:{}:{}:{}:{}",
                        j.job_id,
                        j.status,
                        j.bytes_processed,
                        j.total_bytes,
                        j.parts_uploaded,
                        j.updated_at.timestamp()
                    )
                })
                .collect::<Vec<_>>()
                .join("|");

            let done_count = queue
                .jobs
                .iter()
                .filter(|j| j.status == UploadJobStatus::Done)
                .count();

            if signature != last_signature {
                last_signature = signature;
                let _ = app.emit("agysync:queue-update", &queue);
                if done_count > last_done_count {
                    let _ = app.emit("agysync:refresh", ());
                }
            }
            last_done_count = done_count;

            if !active_jobs.is_empty() {
                was_uploading = true;
                let total_bytes: u64 = active_jobs.iter().map(|j| j.total_bytes).sum();
                let done_bytes: u64 = active_jobs.iter().map(|j| j.bytes_processed).sum();
                let total_speed_mb: f64 = active_jobs
                    .iter()
                    .map(|j| j.speed_bytes_per_sec as f64 / (1024.0 * 1024.0))
                    .sum();
                let pct = if total_bytes > 0 {
                    ((done_bytes as f64 / total_bytes as f64) * 100.0).min(100.0)
                } else {
                    0.0
                };

                let suffix = if EXIT_AFTER_UPLOADS_REQUESTED.load(Ordering::SeqCst)
                    || cfg.transfers.auto_exit_after_uploads
                {
                    " · cerrará al terminar"
                } else {
                    ""
                };

                let tooltip = if total_speed_mb > 0.05 {
                    format!(
                        "agysync — Subiendo {} proyecto(s) ({:.0}% · {:.1} MB/s){}",
                        active_jobs.len(),
                        pct,
                        total_speed_mb,
                        suffix
                    )
                } else {
                    format!(
                        "agysync — Procesando {} proyecto(s) ({:.0}%){}",
                        active_jobs.len(),
                        pct,
                        suffix
                    )
                };
                update_tray_with_tooltip(&app, TrayHealth::Syncing, &tooltip);
            } else if was_uploading {
                was_uploading = false;
                let has_failed_or_consent = queue.jobs.iter().any(|j| {
                    matches!(
                        j.status,
                        UploadJobStatus::Failed | UploadJobStatus::AwaitingGofileConsent
                    )
                });
                let next_health = if has_failed_or_consent {
                    TrayHealth::ConflictOrError
                } else if cfg.paused {
                    TrayHealth::Paused
                } else {
                    load_state(&eff)
                        .map(|s| s.health)
                        .unwrap_or(TrayHealth::Synced)
                };
                update_tray_health(&app, next_health);
                let _ = app.emit("agysync:refresh", ());

                let window_hidden = app
                    .get_webview_window("main")
                    .and_then(|w| w.is_visible().ok())
                    .map(|visible| !visible)
                    .unwrap_or(true);

                if EXIT_AFTER_UPLOADS_REQUESTED.load(Ordering::SeqCst)
                    || (cfg.transfers.auto_exit_after_uploads
                        && window_hidden
                        && !has_failed_or_consent)
                {
                    app.exit(0);
                    break;
                }
            } else if companion_mode && last_companion_check.elapsed() >= Duration::from_secs(8) {
                last_companion_check = Instant::now();
                // Companion lifecycle: stay alive silently in tray while Antigravity is open,
                // keep finishing any background uploads if Antigravity closes, and exit cleanly
                // once Antigravity is gone, uploads are done, and the user doesn't have the window open.
                let window_hidden = app
                    .get_webview_window("main")
                    .and_then(|w| w.is_visible().ok())
                    .map(|visible| !visible)
                    .unwrap_or(true);

                if window_hidden {
                    if is_antigravity_process_running() {
                        saw_antigravity_alive = true;
                    } else if saw_antigravity_alive
                        || started_at.elapsed() > Duration::from_secs(60)
                    {
                        app.exit(0);
                        break;
                    }
                }
            }
        }
    });
}

fn is_antigravity_process_running() -> bool {
    #[cfg(target_os = "windows")]
    {
        let mut cmd = Command::new("tasklist");
        cmd.args(["/FI", "IMAGENAME eq Antigravity.exe", "/NH"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW);
        if let Ok(out) = cmd.output() {
            let text = String::from_utf8_lossy(&out.stdout).to_ascii_lowercase();
            return text.contains("antigravity.exe");
        }
        false
    }
    #[cfg(not(target_os = "windows"))]
    {
        Command::new("pgrep")
            .args(["-i", "antigravity"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }
}

fn show_main_window(app: &AppHandle, tab: Option<&str>) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
    if let Some(t) = tab {
        let _ = app.emit("agysync:navigate", t);
    }
}

fn tooltip_for_health(health: TrayHealth) -> &'static str {
    match health {
        TrayHealth::Synced => "agysync — Sincronizado",
        TrayHealth::Syncing => "agysync — Sincronizando...",
        TrayHealth::OfflineQueued => "agysync — Cambios en cola (sin internet)",
        TrayHealth::ConflictOrError => "agysync — Conflicto o error detectado",
        TrayHealth::Paused => "agysync — Sincronización pausada",
    }
}

/// Generate a crisp 32x32 RGBA circular badge icon reflecting live sync health.
fn build_status_icon(health: TrayHealth) -> Image<'static> {
    let (r, g, b): (u8, u8, u8) = match health {
        TrayHealth::Synced => (34, 197, 94),          // Green
        TrayHealth::Syncing => (59, 130, 246),        // Blue
        TrayHealth::OfflineQueued => (245, 158, 11),  // Amber
        TrayHealth::ConflictOrError => (239, 68, 68), // Red
        TrayHealth::Paused => (148, 163, 184),        // Slate gray
    };

    const SIZE: u32 = 32;
    let mut rgba = vec![0u8; (SIZE * SIZE * 4) as usize];
    let center = 15.5f32;

    for y in 0..SIZE {
        for x in 0..SIZE {
            let dx = x as f32 - center;
            let dy = y as f32 - center;
            let dist = (dx * dx + dy * dy).sqrt();
            let idx = ((y * SIZE + x) * 4) as usize;

            if dist <= 13.5 {
                // Dark border ring + bright inner badge + subtle center dot
                if dist >= 11.2 {
                    rgba[idx] = 15;
                    rgba[idx + 1] = 23;
                    rgba[idx + 2] = 42;
                    rgba[idx + 3] = 255;
                } else if dist <= 4.2 {
                    rgba[idx] = 255;
                    rgba[idx + 1] = 255;
                    rgba[idx + 2] = 255;
                    rgba[idx + 3] = 245;
                } else {
                    rgba[idx] = r;
                    rgba[idx + 1] = g;
                    rgba[idx + 2] = b;
                    rgba[idx + 3] = 255;
                }
            }
        }
    }

    Image::new_owned(rgba, SIZE, SIZE)
}
