use crate::error::{AgySyncError, Result};
use crate::models::SyncConfig;
use directories::BaseDirs;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use tempfile::NamedTempFile;

/// Resolved filesystem locations for Antigravity and `agysync`.
/// All components receive `AppPaths` by injection so tests run fully isolated
/// and production paths adapt cleanly to Windows, Linux, and macOS.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppPaths {
    pub home_dir: PathBuf,
    pub gemini_dir: PathBuf,
    pub antigravity_dir: PathBuf,
    pub gemini_config_dir: PathBuf,
    pub agysync_dir: PathBuf,
    pub vault_dir: PathBuf,
    pub config_file: PathBuf,
    pub state_file: PathBuf,
    pub lock_file: PathBuf,
    pub log_file: PathBuf,
}

impl AppPaths {
    /// Detect default paths for the current OS, honoring optional environment overrides:
    /// - `AGYSYNC_HOME`
    /// - `AGYSYNC_GEMINI_DIR`
    /// - `AGYSYNC_DIR`
    pub fn detect() -> Result<Self> {
        let home_dir = match std::env::var_os("AGYSYNC_HOME") {
            Some(v) if !v.is_empty() => PathBuf::from(v),
            _ => BaseDirs::new()
                .map(|b| b.home_dir().to_path_buf())
                .ok_or_else(|| {
                    AgySyncError::Config("Could not determine user home directory".to_string())
                })?,
        };

        let gemini_dir = match std::env::var_os("AGYSYNC_GEMINI_DIR") {
            Some(v) if !v.is_empty() => PathBuf::from(v),
            _ => home_dir.join(".gemini"),
        };

        let agysync_dir = match std::env::var_os("AGYSYNC_DIR") {
            Some(v) if !v.is_empty() => PathBuf::from(v),
            _ => home_dir.join(".agysync"),
        };

        Ok(Self::from_roots(home_dir, gemini_dir, agysync_dir))
    }

    /// Construct deterministic paths from explicit roots (used by tests and custom setups).
    pub fn from_roots(home_dir: PathBuf, gemini_dir: PathBuf, agysync_dir: PathBuf) -> Self {
        let antigravity_dir = gemini_dir.join("antigravity");
        let gemini_config_dir = gemini_dir.join("config");
        let vault_dir = agysync_dir.join("vault");
        let config_file = agysync_dir.join("config.toml");
        let state_file = agysync_dir.join("state.json");
        let lock_file = agysync_dir.join("agysync.lock");
        let log_file = agysync_dir.join("sync.log");

        Self {
            home_dir,
            gemini_dir,
            antigravity_dir,
            gemini_config_dir,
            agysync_dir,
            vault_dir,
            config_file,
            state_file,
            lock_file,
            log_file,
        }
    }

    /// Return a copy of `AppPaths` with `gemini_dir` overridden if configured in `SyncConfig`.
    pub fn with_config_overrides(&self, config: &SyncConfig) -> Self {
        match &config.gemini_dir_override {
            Some(custom_gemini) => Self::from_roots(
                self.home_dir.clone(),
                custom_gemini.clone(),
                self.agysync_dir.clone(),
            ),
            None => self.clone(),
        }
    }

    /// Ensure the `~/.agysync` data directory exists.
    pub fn ensure_agysync_dir(&self) -> Result<()> {
        fs::create_dir_all(&self.agysync_dir)
            .map_err(|e| AgySyncError::io_path(&self.agysync_dir, e))
    }

    pub fn hooks_file(&self) -> PathBuf {
        self.gemini_config_dir.join("hooks.json")
    }

    pub fn transfers_file(&self) -> PathBuf {
        self.vault_dir.join("transfers.json")
    }

    pub fn dirty_projects_file(&self) -> PathBuf {
        self.agysync_dir.join("dirty_projects.json")
    }

    pub fn upload_queue_file(&self) -> PathBuf {
        self.agysync_dir.join("upload_queue.json")
    }

    pub fn worker_lock_file(&self) -> PathBuf {
        self.agysync_dir.join("worker.lock")
    }

    pub fn gui_lock_file(&self) -> PathBuf {
        self.agysync_dir.join("gui.lock")
    }

    pub fn gui_show_flag_file(&self) -> PathBuf {
        self.agysync_dir.join("gui_show.flag")
    }

    pub fn staging_dir(&self) -> PathBuf {
        self.agysync_dir.join("staging")
    }

    pub fn skill_dir(&self) -> PathBuf {
        self.gemini_config_dir.join("skills").join("agysync")
    }

    pub fn skill_file(&self) -> PathBuf {
        self.skill_dir().join("SKILL.md")
    }

    /// Suggested default folder for downloaded projects, adapting naturally to the OS.
    pub fn suggested_projects_dir(&self) -> PathBuf {
        for candidate in ["Projects", "Proyectos", "projects"] {
            let p = self.home_dir.join(candidate);
            if p.is_dir() {
                return p;
            }
        }
        self.home_dir.join("Projects")
    }
}

/// Atomically write raw bytes to `target` via a temporary file in the same directory + rename.
/// Never mutates a live target file in-place.
pub fn atomic_write_bytes(target: &Path, data: &[u8]) -> Result<()> {
    let parent = target.parent().ok_or_else(|| {
        AgySyncError::Config(format!("Target path has no parent: {}", target.display()))
    })?;
    fs::create_dir_all(parent).map_err(|e| AgySyncError::io_path(parent, e))?;

    let mut tmp = NamedTempFile::new_in(parent).map_err(|e| AgySyncError::io_path(parent, e))?;
    tmp.write_all(data)
        .map_err(|e| AgySyncError::io_path(target, e))?;
    tmp.as_file()
        .sync_all()
        .map_err(|e| AgySyncError::io_path(target, e))?;

    // On Windows, `MoveFileExW` can transiently return `ERROR_ACCESS_DENIED` (5) or
    // `ERROR_SHARING_VIOLATION` (32) if another thread/antivirus momentarily holds a read handle.
    let mut attempt = 0u32;
    loop {
        match tmp.persist(target) {
            Ok(_) => return Ok(()),
            Err(persist_err) => {
                let raw = persist_err.error.raw_os_error();
                let retryable = persist_err.error.kind() == std::io::ErrorKind::PermissionDenied
                    || raw == Some(5)
                    || raw == Some(32);
                if retryable && attempt < 8 {
                    attempt += 1;
                    tmp = persist_err.file;
                    std::thread::sleep(std::time::Duration::from_millis(20 * u64::from(attempt)));
                    continue;
                }
                return Err(AgySyncError::io_path(target, persist_err.error));
            }
        }
    }
}

/// Atomically write UTF-8 text to `target`.
pub fn atomic_write_str(target: &Path, content: &str) -> Result<()> {
    atomic_write_bytes(target, content.as_bytes())
}

/// Load `config.toml` if it exists, or return defaults without modifying disk.
pub fn load_config(paths: &AppPaths) -> Result<SyncConfig> {
    if !paths.config_file.exists() {
        return Ok(SyncConfig::default());
    }
    let raw = fs::read_to_string(&paths.config_file)
        .map_err(|e| AgySyncError::io_path(&paths.config_file, e))?;
    let clean = raw.trim_start_matches('\u{FEFF}');
    toml::from_str(clean).map_err(|e| AgySyncError::Toml(e.to_string()))
}

/// Persist `SyncConfig` atomically to `config.toml`.
pub fn save_config(paths: &AppPaths, config: &SyncConfig) -> Result<()> {
    let serialized =
        toml::to_string_pretty(config).map_err(|e| AgySyncError::Toml(e.to_string()))?;
    atomic_write_str(&paths.config_file, &serialized)
}

/// Return a human-readable hostname for the current computer.
pub fn current_machine_name() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| crate::models::OsKind::current().as_str().to_string())
}

/// Return the permanent user-chosen name for this computer if set in `config.toml`,
/// falling back to the OS hostname.
pub fn effective_machine_name(config: &SyncConfig) -> String {
    config
        .machine_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(current_machine_name)
}

/// Ensure `config.machine_id` is initialized and persisted to `config.toml` if newly generated.
pub fn ensure_persisted_machine_id(paths: &AppPaths, config: &mut SyncConfig) -> String {
    let (id, created) = config.ensure_machine_id();
    if created {
        let _ = save_config(paths, config);
    }
    id
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::WorkspaceMapping;
    use tempfile::TempDir;

    #[test]
    fn config_round_trip_is_atomic_and_isolated() {
        let dir = TempDir::new().unwrap();
        let paths = AppPaths::from_roots(
            dir.path().join("home"),
            dir.path().join("home/.gemini"),
            dir.path().join("home/.agysync"),
        );

        let default_cfg = load_config(&paths).unwrap();
        assert_eq!(default_cfg, SyncConfig::default());

        let mut cfg = default_cfg;
        cfg.scope.sync_mcp_config = true;
        cfg.workspaces.push(WorkspaceMapping {
            alias: "projects".to_string(),
            local_path: PathBuf::from(r"D:\PROJECTS"),
            project_id: None,
            last_synced_sha256: None,
            last_synced_at_unix_secs: None,
        });

        save_config(&paths, &cfg).unwrap();
        let reloaded = load_config(&paths).unwrap();
        assert_eq!(reloaded, cfg);
    }
}
