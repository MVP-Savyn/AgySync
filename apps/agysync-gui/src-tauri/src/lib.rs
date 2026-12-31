mod commands;
mod tray;

use agysync_core::config::{load_config, AppPaths};
use agysync_core::manifest::load_state;
use agysync_core::models::TrayHealth;
use agysync_core::queue::has_active_uploads;
use fs2::FileExt;
use std::fs::{self, OpenOptions};
use tauri::{Manager, WindowEvent};
use tauri_plugin_autostart::MacosLauncher;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let start_minimized = std::env::args().any(|a| a == "--minimized");
    let companion_mode = std::env::args().any(|a| a == "--companion");

    // Enforce a single running GUI/tray instance across OSes (essential when Antigravity hooks
    // auto-launch `agysync-gui --minimized --companion`). If already running and launched
    // interactively, signal the existing instance to reveal & focus its window.
    let _single_instance_guard = AppPaths::detect().ok().and_then(|paths| {
        let _ = fs::create_dir_all(&paths.agysync_dir);
        let lock_file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(paths.gui_lock_file())
            .ok()?;
        match lock_file.try_lock_exclusive() {
            Ok(()) => Some(lock_file),
            Err(_) => {
                if !start_minimized {
                    let _ = fs::write(paths.gui_show_flag_file(), b"show");
                }
                std::process::exit(0);
            }
        }
    });

    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_autostart::init(
            MacosLauncher::LaunchAgent,
            Some(vec!["--minimized"]),
        ))
        .setup(move |app| {
            let initial_health = AppPaths::detect()
                .ok()
                .and_then(|p| {
                    let cfg = load_config(&p).ok()?;
                    let eff = p.with_config_overrides(&cfg);
                    if has_active_uploads(&eff) {
                        return Some(TrayHealth::Syncing);
                    }
                    if cfg.paused {
                        return Some(TrayHealth::Paused);
                    }
                    load_state(&eff).ok().map(|s| s.health)
                })
                .unwrap_or(TrayHealth::Synced);

            tray::setup_tray(app.handle(), initial_health, companion_mode)?;

            if !start_minimized {
                if let Some(window) = app.get_webview_window("main") {
                    let _ = window.show();
                    let _ = window.set_focus();
                }
            }

            Ok(())
        })
        .on_window_event(|window, event| {
            // Keep living in System Tray when the user closes the dashboard window
            // (especially critical while background project uploads are active).
            if let WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = window.hide();
            }
        })
        .invoke_handler(tauri::generate_handler![
            commands::get_dashboard_snapshot,
            commands::save_sync_config,
            commands::trigger_sync_now,
            commands::toggle_pause,
            commands::install_agysync_hooks,
            commands::uninstall_agysync_hooks,
            commands::install_agysync_skill,
            commands::uninstall_agysync_skill,
            commands::run_environment_doctor,
            commands::start_github_device_login,
            commands::poll_github_device_login,
            commands::connect_with_pat,
            commands::connect_with_gh_cli,
            commands::disconnect_github,
            commands::resolve_conflict_item,
            commands::resolve_all_conflicts,
            commands::get_projects_overview,
            commands::refresh_remote_transfers,
            commands::enqueue_project_upload,
            commands::enqueue_all_projects_upload,
            commands::get_upload_queue_status,
            commands::cancel_upload_job_cmd,
            commands::cancel_all_upload_jobs_cmd,
            commands::dismiss_upload_job_cmd,
            commands::retry_upload_job_cmd,
            commands::download_and_restore_bundle,
            commands::restore_bundle_from_local_file,
            commands::set_auto_exit_after_uploads,
            commands::set_default_projects_dir,
            commands::open_local_folder,
            commands::remap_project_location,
            commands::resolve_project_github_url,
            commands::set_permanent_machine_name,
            commands::archive_machine,
            commands::start_onboarding_github_login,
            commands::cancel_onboarding_github_login,
            commands::poll_onboarding_device_auth,
            commands::onboarding_check_antigravity,
            commands::onboarding_setup_github_storage,
            commands::onboarding_activate_integration,
            commands::complete_onboarding,
        ])
        .run(tauri::generate_context!())
        .expect("error while running agysync GUI");
}
