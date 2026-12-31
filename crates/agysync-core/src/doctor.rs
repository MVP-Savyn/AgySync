use crate::config::{load_config, redact_sensitive_text, AppPaths};
use crate::git_engine::GitEngine;
use crate::hooks::are_hooks_installed;
use crate::manifest::load_state;
use crate::models::{DoctorCheck, DoctorReport};
use std::path::Path;

pub fn is_vault_isolated(vault_dir: &Path, gemini_dir: &Path) -> bool {
    let vault_norm = std::fs::canonicalize(vault_dir).unwrap_or_else(|_| vault_dir.to_path_buf());
    let gemini_norm =
        std::fs::canonicalize(gemini_dir).unwrap_or_else(|_| gemini_dir.to_path_buf());
    #[cfg(target_os = "windows")]
    {
        let v = vault_norm.to_string_lossy().to_ascii_lowercase();
        let g = gemini_norm
            .to_string_lossy()
            .to_ascii_lowercase()
            .trim_end_matches(['\\', '/'])
            .to_string();
        !(v == g || v.starts_with(&format!("{g}\\")) || v.starts_with(&format!("{g}/")))
    }
    #[cfg(not(target_os = "windows"))]
    {
        !vault_norm.starts_with(&gemini_norm)
    }
}

/// Inspect the local environment, Vault integrity, Git availability, hooks, and sync state.
pub fn run_doctor(paths: &AppPaths) -> DoctorReport {
    let mut checks = Vec::new();

    // 1. Git binary
    match GitEngine::check_git_version() {
        Ok(ver) => checks.push(DoctorCheck {
            name: "git_binary".to_string(),
            ok: true,
            detail: ver,
        }),
        Err(e) => checks.push(DoctorCheck {
            name: "git_binary".to_string(),
            ok: false,
            detail: e.to_string(),
        }),
    }

    // 2. Config file validity
    let config = match load_config(paths) {
        Ok(cfg) => {
            checks.push(DoctorCheck {
                name: "config_toml".to_string(),
                ok: true,
                detail: format!("Loaded ({})", paths.config_file.display()),
            });
            cfg
        }
        Err(e) => {
            checks.push(DoctorCheck {
                name: "config_toml".to_string(),
                ok: false,
                detail: e.to_string(),
            });
            return DoctorReport {
                healthy: false,
                checks,
            };
        }
    };

    let effective = paths.with_config_overrides(&config);

    // 3. Antigravity directory exists
    let agy_exists = effective.antigravity_dir.is_dir();
    checks.push(DoctorCheck {
        name: "antigravity_dir".to_string(),
        ok: agy_exists,
        detail: if agy_exists {
            format!("Found at {}", effective.antigravity_dir.display())
        } else {
            format!("Not found at {}", effective.antigravity_dir.display())
        },
    });

    // 4. Vault isolation invariant (Vault must NOT live inside ~/.gemini/)
    let vault_isolated = is_vault_isolated(&effective.vault_dir, &effective.gemini_dir);
    checks.push(DoctorCheck {
        name: "vault_isolation".to_string(),
        ok: vault_isolated,
        detail: if vault_isolated {
            format!("Isolated Vault at {}", effective.vault_dir.display())
        } else {
            "CRITICAL: Vault must never be placed inside ~/.gemini/".to_string()
        },
    });

    // 5. Vault git repo & remote
    let git = GitEngine::new(&effective.vault_dir);
    let repo_ok = git.is_repo();
    let remote = git.get_remote_url().or(config.git.remote_url.clone());
    checks.push(DoctorCheck {
        name: "vault_git_repo".to_string(),
        ok: repo_ok,
        detail: match (repo_ok, remote) {
            (true, Some(r)) => format!("Initialized (origin: {})", redact_sensitive_text(&r)),
            (true, None) => "Initialized locally (no remote configured yet)".to_string(),
            (false, _) => "Vault Git repository not initialized yet".to_string(),
        },
    });

    // 6. Lifecycle hooks
    match are_hooks_installed(&effective) {
        Ok(true) => checks.push(DoctorCheck {
            name: "lifecycle_hooks".to_string(),
            ok: true,
            detail: format!("Installed in {}", effective.hooks_file().display()),
        }),
        Ok(false) => checks.push(DoctorCheck {
            name: "lifecycle_hooks".to_string(),
            ok: false,
            detail: format!("Not installed in {}", effective.hooks_file().display()),
        }),
        Err(e) => checks.push(DoctorCheck {
            name: "lifecycle_hooks".to_string(),
            ok: false,
            detail: e.to_string(),
        }),
    }

    // 7. Pending queue & unresolved conflicts
    match load_state(&effective) {
        Ok(state) => {
            let unresolved = state.conflicts.iter().filter(|c| !c.resolved).count();
            checks.push(DoctorCheck {
                name: "sync_state".to_string(),
                ok: unresolved == 0,
                detail: format!(
                    "health={:?}, tracked_files={}, pending_remote_push={}, unresolved_conflicts={}",
                    state.health,
                    state.manifest.len(),
                    state.pending_remote_push,
                    unresolved
                ),
            });
        }
        Err(e) => checks.push(DoctorCheck {
            name: "sync_state".to_string(),
            ok: false,
            detail: e.to_string(),
        }),
    }

    let healthy = checks.iter().all(|c| c.ok);
    DoctorReport { healthy, checks }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hooks::install_hooks;
    use std::path::Path;
    use tempfile::TempDir;

    #[test]
    fn doctor_reports_healthy_when_environment_is_initialized() {
        let dir = TempDir::new().unwrap();
        let paths = AppPaths::from_roots(
            dir.path().join("home"),
            dir.path().join("home/.gemini"),
            dir.path().join("home/.agysync"),
        );
        std::fs::create_dir_all(&paths.antigravity_dir).unwrap();
        GitEngine::new(&paths.vault_dir)
            .ensure_initialized("main", None)
            .unwrap();
        install_hooks(&paths, Path::new("/usr/local/bin/agysync-cli")).unwrap();

        let report = run_doctor(&paths);
        assert!(report.healthy, "expected healthy report, got: {report:?}");
    }
}
