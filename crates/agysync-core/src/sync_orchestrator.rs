use crate::config::AppPaths;
use crate::error::Result;
use crate::git_engine::{GitEngine, PullOutcome, PushOutcome};
use crate::locking::SyncLock;
use crate::logging::append_log;
use crate::manifest::{load_state, save_state};
use crate::models::{OsKind, SyncConfig, SyncReport, TrayHealth};
use crate::sqlite_sync::{export_conversation_summaries, import_conversation_summaries};
use crate::vault_sync::{Clock, VaultSyncEngine};
use std::time::Duration;

/// High-level coordinator combining exclusive locking, Git remote sync, Vault atomic sync,
/// offline queue persistence, and rotating logs. Shared by `agysync-cli` and `agysync-gui`.
pub struct SyncOrchestrator;

impl SyncOrchestrator {
    /// Pull remote commits into Vault, import changes atomically into live Antigravity dirs,
    /// and flush any queued offline push if connectivity has returned.
    pub fn pull(
        paths: &AppPaths,
        config: &SyncConfig,
        os: OsKind,
        token: Option<&str>,
        lock_timeout: Duration,
        clock: &dyn Clock,
    ) -> Result<SyncReport> {
        let effective = paths.with_config_overrides(config);
        if config.paused {
            append_log(&effective, "INFO", "Pull skipped because sync is paused");
            return Ok(SyncReport::default());
        }

        let _lock = SyncLock::acquire_with_timeout(&effective, lock_timeout)?;
        let mut state = load_state(&effective)?;
        state.health = TrayHealth::Syncing;
        let _ = save_state(&effective, &state);

        let git = GitEngine::new(&effective.vault_dir);
        git.ensure_initialized(&config.git.branch, config.git.remote_url.as_deref())?;

        let mut warnings = Vec::new();
        let mut offline = false;

        let host = hostname_fallback();
        match git.pull_rebase(&config.git.branch, &host, clock, token)? {
            PullOutcome::UpToDateOrPulled | PullOutcome::NoRemote | PullOutcome::RemoteEmpty => {}
            PullOutcome::OfflineOrFailed(reason) => {
                offline = true;
                append_log(&effective, "WARN", &format!("Pull remote offline/failed: {reason}"));
                warnings.push(format!("Remote pull skipped (offline): {reason}"));
            }
            PullOutcome::RebaseRecovered { backup_branch } => {
                let msg = format!(
                    "Rebase conflict recovered automatically; local commits preserved on {backup_branch}"
                );
                append_log(&effective, "WARN", &msg);
                warnings.push(msg);
            }
        }

        let engine = VaultSyncEngine::new(effective.clone(), config.clone(), os)?;
        let mut report = engine.import_from_vault(&mut state, clock)?;
        if let Err(e) = import_conversation_summaries(&effective, config, os) {
            append_log(
                &effective,
                "WARN",
                &format!("SQLite summaries import warning: {e}"),
            );
            warnings.push(format!("SQLite summaries merge skipped: {e}"));
        }
        report.warnings.extend(warnings);

        // Retry queued offline commits if we are back online.
        if state.pending_remote_push && !offline && config.git.auto_push {
            match git.push(&config.git.branch, token)? {
                PushOutcome::Pushed => {
                    state.pending_remote_push = false;
                    append_log(&effective, "INFO", "Flushed previously queued offline commits");
                }
                PushOutcome::NoRemote => {
                    state.pending_remote_push = false;
                }
                PushOutcome::OfflineOrFailed(reason) => {
                    append_log(
                        &effective,
                        "WARN",
                        &format!("Retry push still offline: {reason}"),
                    );
                }
            }
        }

        state.last_sync_at = Some(clock.now());
        state.last_error = None;
        state.health = compute_health(&state, offline);
        report.pending_remote_push = state.pending_remote_push;
        save_state(&effective, &state)?;

        append_log(
            &effective,
            "INFO",
            &format!(
                "Pull finished: copied={}, updated={}, deleted={}, conflicts={}",
                report.copied,
                report.updated,
                report.deleted,
                report.conflicts.len()
            ),
        );
        Ok(report)
    }

    /// Export live Antigravity files into Vault (normalized + sanitized), always commit locally,
    /// and push to remote (marking `pending_remote_push = true` if offline).
    pub fn push(
        paths: &AppPaths,
        config: &SyncConfig,
        os: OsKind,
        token: Option<&str>,
        lock_timeout: Duration,
        clock: &dyn Clock,
    ) -> Result<SyncReport> {
        let effective = paths.with_config_overrides(config);
        if config.paused {
            append_log(&effective, "INFO", "Push skipped because sync is paused");
            return Ok(SyncReport::default());
        }

        let _lock = SyncLock::acquire_with_timeout(&effective, lock_timeout)?;
        let mut state = load_state(&effective)?;
        state.health = TrayHealth::Syncing;
        let _ = save_state(&effective, &state);

        let git = GitEngine::new(&effective.vault_dir);
        git.ensure_initialized(&config.git.branch, config.git.remote_url.as_deref())?;

        let engine = VaultSyncEngine::new(effective.clone(), config.clone(), os)?;
        let mut report = engine.export_to_vault(&mut state, clock)?;
        if let Err(e) = export_conversation_summaries(&effective, config, os) {
            append_log(
                &effective,
                "WARN",
                &format!("SQLite summaries export warning: {e}"),
            );
            report
                .warnings
                .push(format!("SQLite summaries export skipped: {e}"));
        }

        let commit_msg = format!(
            "sync({}): {}",
            os.as_str(),
            clock.now().format("%Y-%m-%d %H:%M:%SZ")
        );
        let committed = git.commit_all(&commit_msg)?;

        let mut offline = false;
        if config.git.auto_push && (committed || state.pending_remote_push) {
            match git.push(&config.git.branch, token)? {
                PushOutcome::Pushed => {
                    state.pending_remote_push = false;
                }
                PushOutcome::NoRemote => {
                    state.pending_remote_push = false;
                }
                PushOutcome::OfflineOrFailed(reason) => {
                    offline = true;
                    state.pending_remote_push = true;
                    append_log(
                        &effective,
                        "WARN",
                        &format!("Push failed (queued offline): {reason}"),
                    );
                    report
                        .warnings
                        .push(format!("Changes committed locally; remote push queued: {reason}"));
                }
            }
        }

        state.last_sync_at = Some(clock.now());
        state.last_error = None;
        state.health = compute_health(&state, offline);
        report.pending_remote_push = state.pending_remote_push;
        save_state(&effective, &state)?;

        append_log(
            &effective,
            "INFO",
            &format!(
                "Push finished: copied={}, updated={}, deleted={}, redacted={}, pending_push={}",
                report.copied,
                report.updated,
                report.deleted,
                report.redacted_files,
                state.pending_remote_push
            ),
        );
        Ok(report)
    }

    /// Run a full pull followed by a push (used by GUI "Sincronizar ahora" and `agysync-cli sync`).
    pub fn sync_now(
        paths: &AppPaths,
        config: &SyncConfig,
        os: OsKind,
        token: Option<&str>,
        lock_timeout: Duration,
        clock: &dyn Clock,
    ) -> Result<SyncReport> {
        let pull_rep = Self::pull(paths, config, os, token, lock_timeout, clock)?;
        let mut push_rep = Self::push(paths, config, os, token, lock_timeout, clock)?;
        push_rep.copied += pull_rep.copied;
        push_rep.updated += pull_rep.updated;
        push_rep.deleted += pull_rep.deleted;
        push_rep.skipped += pull_rep.skipped;
        push_rep.conflicts.extend(pull_rep.conflicts);
        push_rep.warnings.extend(pull_rep.warnings);
        Ok(push_rep)
    }
}

fn compute_health(state: &crate::models::SyncState, offline: bool) -> TrayHealth {
    let has_unresolved = state.conflicts.iter().any(|c| !c.resolved);
    if has_unresolved || state.last_error.is_some() {
        TrayHealth::ConflictOrError
    } else if state.pending_remote_push || offline {
        TrayHealth::OfflineQueued
    } else {
        TrayHealth::Synced
    }
}

fn hostname_fallback() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| OsKind::current().as_str().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::atomic_write_str;
    use crate::models::WorkspaceMapping;
    use chrono::{DateTime, TimeZone, Utc};
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use tempfile::TempDir;

    struct FixedClock(DateTime<Utc>);
    impl Clock for FixedClock {
        fn now(&self) -> DateTime<Utc> {
            self.0
        }
    }

    fn init_bare(dir: &Path) -> String {
        let out = Command::new("git")
            .arg("init")
            .arg("--bare")
            .arg(dir)
            .output()
            .unwrap();
        assert!(out.status.success());
        dir.to_string_lossy().to_string()
    }

    #[test]
    fn full_end_to_end_sync_between_two_os_machines_via_bare_git_remote() {
        let tmp = TempDir::new().unwrap();
        let remote = init_bare(&tmp.path().join("origin.git"));
        let clock = FixedClock(Utc.with_ymd_and_hms(2026, 12, 16, 8, 15, 0).unwrap());

        let paths_win = AppPaths::from_roots(
            tmp.path().join("win"),
            tmp.path().join("win/.gemini"),
            tmp.path().join("win/.agysync"),
        );
        let mut cfg_win = SyncConfig::default();
        cfg_win.git.remote_url = Some(remote.clone());
        cfg_win.workspaces.push(WorkspaceMapping {
            alias: "proj".to_string(),
            local_path: PathBuf::from(r"D:\Code\Proj"),
            project_id: None,
            last_synced_sha256: None,
            last_synced_at_unix_secs: None,
        });

        let paths_lin = AppPaths::from_roots(
            tmp.path().join("lin"),
            tmp.path().join("lin/.gemini"),
            tmp.path().join("lin/.agysync"),
        );
        let mut cfg_lin = SyncConfig::default();
        cfg_lin.git.remote_url = Some(remote.clone());
        cfg_lin.workspaces.push(WorkspaceMapping {
            alias: "proj".to_string(),
            local_path: PathBuf::from("/home/dev/Proj"),
            project_id: None,
            last_synced_sha256: None,
            last_synced_at_unix_secs: None,
        });

        // Windows creates GEMINI.md and pushes
        atomic_write_str(
            &paths_win.gemini_config_dir.join("GEMINI.md"),
            "Always build from D:\\Code\\Proj\\Cargo.toml\n",
        )
        .unwrap();
        let push_rep = SyncOrchestrator::push(
            &paths_win,
            &cfg_win,
            OsKind::Windows,
            None,
            Duration::from_secs(5),
            &clock,
        )
        .unwrap();
        assert_eq!(push_rep.copied, 1);
        assert!(!push_rep.pending_remote_push);

        // Linux pulls and receives translated path!
        let pull_rep = SyncOrchestrator::pull(
            &paths_lin,
            &cfg_lin,
            OsKind::Linux,
            None,
            Duration::from_secs(5),
            &clock,
        )
        .unwrap();
        assert_eq!(pull_rep.copied, 1);
        let lin_gemini =
            std::fs::read_to_string(paths_lin.gemini_config_dir.join("GEMINI.md")).unwrap();
        assert!(lin_gemini.contains("/home/dev/Proj/Cargo.toml"));

        // Offline queue test on Linux: point to invalid remote, edit, push -> pending_remote_push = true
        cfg_lin.git.remote_url = Some(tmp.path().join("offline.git").to_string_lossy().to_string());
        atomic_write_str(
            &paths_lin.antigravity_dir.join("knowledge/tip.md"),
            "Offline note\n",
        )
        .unwrap();
        let off_rep = SyncOrchestrator::push(
            &paths_lin,
            &cfg_lin,
            OsKind::Linux,
            None,
            Duration::from_secs(5),
            &clock,
        )
        .unwrap();
        assert!(off_rep.pending_remote_push);
        let st = load_state(&paths_lin).unwrap();
        assert_eq!(st.health, TrayHealth::OfflineQueued);

        // Reconnect Linux remote and run pull -> automatically flushes queued push!
        cfg_lin.git.remote_url = Some(remote);
        SyncOrchestrator::pull(
            &paths_lin,
            &cfg_lin,
            OsKind::Linux,
            None,
            Duration::from_secs(5),
            &clock,
        )
        .unwrap();
        let st_after = load_state(&paths_lin).unwrap();
        assert!(!st_after.pending_remote_push);
        assert_eq!(st_after.health, TrayHealth::Synced);

        // Windows pulls the flushed offline commit!
        let win_pull = SyncOrchestrator::pull(
            &paths_win,
            &cfg_win,
            OsKind::Windows,
            None,
            Duration::from_secs(5),
            &clock,
        )
        .unwrap();
        assert_eq!(win_pull.copied, 1);
        assert!(paths_win.antigravity_dir.join("knowledge/tip.md").exists());
    }
}
