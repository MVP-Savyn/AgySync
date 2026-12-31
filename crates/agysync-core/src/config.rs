use crate::error::{AgySyncError, Result};
use crate::models::{AppSessionKind, BundleRecord, OsKind, SyncConfig};
use directories::BaseDirs;
use fs2::FileExt;
use sha2::{Digest, Sha256};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;
use tempfile::NamedTempFile;

/// Shared Windows process creation flag to prevent console windows flashing from GUI/hooks.
#[cfg(target_os = "windows")]
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Maximum length for the user-chosen permanent machine display name.
pub const MAX_MACHINE_NAME_LEN: usize = 40;

/// Validate that a vault/archive-relative path contains only normal components and no traversal,
/// roots, drive prefixes, backslashes, or NUL bytes.
pub fn validate_safe_relative_path(raw: &str) -> Result<PathBuf> {
    if raw.is_empty() || raw.contains('\0') || raw.contains('\\') || raw.starts_with('/') {
        return Err(AgySyncError::Config(format!(
            "Unsafe relative path rejected: '{raw}'"
        )));
    }
    let mut clean = PathBuf::new();
    for comp in Path::new(raw).components() {
        match comp {
            Component::Normal(part) => clean.push(part),
            _ => {
                return Err(AgySyncError::Config(format!(
                    "Unsafe relative path component rejected: '{raw}'"
                )));
            }
        }
    }
    if clean.as_os_str().is_empty() {
        return Err(AgySyncError::Config(format!(
            "Empty relative path rejected: '{raw}'"
        )));
    }
    Ok(clean)
}

/// Validate that a filename (e.g. from remote `transfers.json`) is a single safe path segment.
pub fn validate_single_filename(raw: &str) -> Result<String> {
    if raw.is_empty()
        || raw == "."
        || raw == ".."
        || raw.contains('\0')
        || raw.contains('/')
        || raw.contains('\\')
        || raw.contains(':')
    {
        return Err(AgySyncError::Config(format!(
            "Unsafe filename rejected: '{raw}'"
        )));
    }
    let mut comps = Path::new(raw).components();
    match (comps.next(), comps.next()) {
        (Some(Component::Normal(_)), None) => Ok(raw.to_string()),
        _ => Err(AgySyncError::Config(format!(
            "Unsafe filename rejected: '{raw}'"
        ))),
    }
}

/// Convert an arbitrary identifier into a filesystem/Git-tag safe ASCII slug.
pub fn sanitize_slug(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches(|c| c == '_' || c == '-');
    if trimmed.is_empty() {
        "item".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Validate that `raw_url` uses `https://` and targets one of `allowed_hosts`
/// (exact host or subdomain when prefixed with `.`).
pub fn is_allowed_https_url(raw_url: &str, allowed_hosts: &[&str]) -> bool {
    let Ok(parsed) = reqwest::Url::parse(raw_url) else {
        return false;
    };
    if parsed.scheme() != "https" || !parsed.username().is_empty() || parsed.password().is_some() {
        return false;
    }
    let Some(host) = parsed.host_str().map(|h| h.to_ascii_lowercase()) else {
        return false;
    };
    allowed_hosts.iter().any(|allowed| {
        let a = allowed.to_ascii_lowercase();
        if let Some(suffix) = a.strip_prefix('.') {
            host == suffix || host.ends_with(&a)
        } else {
            host == a
        }
    })
}

/// Redact embedded credentials (`scheme://user:pass@host`) and auth header values from log/error text.
pub fn redact_sensitive_text(input: &str) -> String {
    if !input.contains('@')
        && !input.to_ascii_lowercase().contains("authorization")
        && !input.to_ascii_lowercase().contains("bearer ")
        && !input.to_ascii_lowercase().contains("basic ")
    {
        return input.to_string();
    }
    static URL_CRED_RE: OnceLock<regex::Regex> = OnceLock::new();
    static HDR_RE: OnceLock<regex::Regex> = OnceLock::new();
    let url_re = URL_CRED_RE.get_or_init(|| {
        regex::Regex::new(r"(?i)(https?://)([^/\s:@]+):([^/\s@]+)@").expect("url cred regex")
    });
    let hdr_re = HDR_RE.get_or_init(|| {
        regex::Regex::new(r"(?i)(authorization\s*[:=]\s*(?:basic|bearer)\s+)[^\s,;]+")
            .expect("auth header regex")
    });
    let step1 = url_re.replace_all(input, "${1}***:***@");
    hdr_re.replace_all(&step1, "${1}***").into_owned()
}

/// Resolved filesystem locations for Antigravity and `agysync`.
/// All components receive `AppPaths` by injection so tests run fully isolated
/// and production paths adapt cleanly to Windows, Linux, and macOS.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppPaths {
    pub session: AppSessionKind,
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
    pub opencode_config_dir: PathBuf,
    pub opencode_data_dir: PathBuf,
    pub opencode_vault_dir: PathBuf,
    pub opencode_state_file: PathBuf,
    pub opencode_lock_file: PathBuf,
}

impl AppPaths {
    /// Detect default paths for the current OS, honoring optional environment overrides:
    /// - `AGYSYNC_HOME`
    /// - `AGYSYNC_GEMINI_DIR`
    /// - `AGYSYNC_DIR`
    /// - `AGYSYNC_OPENCODE_CONFIG_DIR`
    /// - `AGYSYNC_OPENCODE_DATA_DIR`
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

        let mut paths = Self::from_roots(home_dir, gemini_dir, agysync_dir);

        if let Some(v) = std::env::var_os("AGYSYNC_OPENCODE_CONFIG_DIR") {
            if !v.is_empty() {
                paths.opencode_config_dir = PathBuf::from(v);
            }
        } else if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
            if !xdg.is_empty() {
                paths.opencode_config_dir = PathBuf::from(xdg).join("opencode");
            }
        }

        if let Some(v) = std::env::var_os("AGYSYNC_OPENCODE_DATA_DIR") {
            if !v.is_empty() {
                paths.opencode_data_dir = PathBuf::from(v);
            }
        } else if let Some(xdg) = std::env::var_os("XDG_DATA_HOME") {
            if !xdg.is_empty() {
                paths.opencode_data_dir = PathBuf::from(xdg).join("opencode");
            }
        }

        Ok(paths)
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
        let opencode_config_dir = {
            let primary = home_dir.join(".config").join("opencode");
            if primary.exists() {
                primary
            } else if cfg!(target_os = "windows") {
                std::env::var_os("APPDATA")
                    .filter(|v| !v.is_empty())
                    .map(|v| PathBuf::from(v).join("opencode"))
                    .filter(|p| p.exists())
                    .unwrap_or(primary)
            } else {
                primary
            }
        };
        let opencode_data_dir = {
            let primary = home_dir.join(".local").join("share").join("opencode");
            if primary.exists() {
                primary
            } else if cfg!(target_os = "windows") {
                std::env::var_os("LOCALAPPDATA")
                    .filter(|v| !v.is_empty())
                    .map(|v| PathBuf::from(v).join("opencode"))
                    .filter(|p| p.exists())
                    .unwrap_or(primary)
            } else {
                primary
            }
        };
        let opencode_vault_dir = agysync_dir.join("opensync-vault");
        let opencode_state_file = agysync_dir.join("opencode_state.json");
        let opencode_lock_file = agysync_dir.join("opensync.lock");

        Self {
            session: AppSessionKind::Antigravity,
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
            opencode_config_dir,
            opencode_data_dir,
            opencode_vault_dir,
            opencode_state_file,
            opencode_lock_file,
        }
    }

    /// Return a copy of `AppPaths` with `gemini_dir` and OpenCode overrides applied from `SyncConfig`.
    pub fn with_config_overrides(&self, config: &SyncConfig) -> Self {
        let mut next = self.clone();
        if let Some(custom_gemini) = &config.gemini_dir_override {
            let rebuilt = Self::from_roots(
                self.home_dir.clone(),
                custom_gemini.clone(),
                self.agysync_dir.clone(),
            );
            next.gemini_dir = rebuilt.gemini_dir;
            next.antigravity_dir = rebuilt.antigravity_dir;
            next.gemini_config_dir = rebuilt.gemini_config_dir;
        }
        if let Some(oc_cfg) = &config.opencode.config_dir_override {
            next.opencode_config_dir = oc_cfg.clone();
        }
        if let Some(oc_data) = &config.opencode.data_dir_override {
            next.opencode_data_dir = oc_data.clone();
        }
        next
    }

    /// Project this `AppPaths` onto an isolated sync session (`Antigravity` -> `vault/`, `state.json`;
    /// `OpenCode` -> `opensync-vault/`, `opencode_state.json`, `opensync.lock`, separate queue/staging).
    pub fn for_session(&self, session: AppSessionKind) -> Self {
        let mut next = self.clone();
        next.session = session;
        if session == AppSessionKind::OpenCode {
            next.vault_dir = self.opencode_vault_dir.clone();
            next.state_file = self.opencode_state_file.clone();
            next.lock_file = self.opencode_lock_file.clone();
        }
        next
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
        match self.session {
            AppSessionKind::Antigravity => self.agysync_dir.join("dirty_projects.json"),
            AppSessionKind::OpenCode => self.agysync_dir.join("opencode_dirty_projects.json"),
        }
    }

    pub fn upload_queue_file(&self) -> PathBuf {
        match self.session {
            AppSessionKind::Antigravity => self.agysync_dir.join("upload_queue.json"),
            AppSessionKind::OpenCode => self.agysync_dir.join("opencode_upload_queue.json"),
        }
    }

    pub fn worker_lock_file(&self) -> PathBuf {
        match self.session {
            AppSessionKind::Antigravity => self.agysync_dir.join("worker.lock"),
            AppSessionKind::OpenCode => self.agysync_dir.join("opencode_worker.lock"),
        }
    }

    pub fn gui_lock_file(&self) -> PathBuf {
        self.agysync_dir.join("gui.lock")
    }

    pub fn gui_show_flag_file(&self) -> PathBuf {
        self.agysync_dir.join("gui_show.flag")
    }

    pub fn staging_dir(&self) -> PathBuf {
        match self.session {
            AppSessionKind::Antigravity => self.agysync_dir.join("staging"),
            AppSessionKind::OpenCode => self.agysync_dir.join("opensync_staging"),
        }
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

/// Perform a cross-process locked read-modify-write update on `config.toml`.
/// Never unlinks `config.lock` to avoid lockfile inode races.
pub fn update_config<F>(paths: &AppPaths, mutator: F) -> Result<SyncConfig>
where
    F: FnOnce(&mut SyncConfig),
{
    paths.ensure_agysync_dir()?;
    let lock_path = paths.agysync_dir.join("config.lock");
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

    let mut cfg = load_config(paths)?;
    mutator(&mut cfg);
    let res = save_config(paths, &cfg);
    let _ = lock_file.unlock();
    res?;
    Ok(cfg)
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

/// Read the real OS-level persistent hardware/machine identifier and return a privacy-safe
/// deterministic SHA-256 fingerprint (`hw_<16hex>`).
/// - Windows: `HKLM\SOFTWARE\Microsoft\Cryptography\MachineGuid`
/// - Linux: `/etc/machine-id` (fallback `/var/lib/dbus/machine-id`)
/// - macOS: `IOPlatformUUID` from `ioreg`
pub fn detect_hardware_machine_id() -> Option<String> {
    static CACHED: OnceLock<Option<String>> = OnceLock::new();
    CACHED
        .get_or_init(|| {
            let raw = read_raw_os_machine_id()?;
            let normalized = raw.trim().to_ascii_lowercase();
            if normalized.is_empty() {
                return None;
            }
            let mut hasher = Sha256::new();
            hasher.update(format!(
                "agysync-hw-v1|{}|{}",
                OsKind::current().as_str(),
                normalized
            ));
            let digest = hex::encode(hasher.finalize());
            Some(format!("hw_{}", &digest[..16]))
        })
        .clone()
}

#[cfg(target_os = "windows")]
fn read_raw_os_machine_id() -> Option<String> {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};

    let output = Command::new("reg")
        .args([
            "query",
            r"HKLM\SOFTWARE\Microsoft\Cryptography",
            "/v",
            "MachineGuid",
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.to_ascii_lowercase().starts_with("machineguid") {
            if let Some(guid) = trimmed.split_whitespace().last() {
                if !guid.is_empty() {
                    return Some(guid.to_string());
                }
            }
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn read_raw_os_machine_id() -> Option<String> {
    for path in ["/etc/machine-id", "/var/lib/dbus/machine-id"] {
        if let Ok(raw) = fs::read_to_string(path) {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

#[cfg(target_os = "macos")]
fn read_raw_os_machine_id() -> Option<String> {
    use std::process::{Command, Stdio};

    let output = Command::new("ioreg")
        .args(["-rd1", "-c", "IOPlatformExpertDevice"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    for line in stdout.lines() {
        if line.contains("IOPlatformUUID") {
            if let Some(val) = line.split('=').nth(1) {
                let cleaned = val.trim().trim_matches('"');
                if !cleaned.is_empty() {
                    return Some(cleaned.to_string());
                }
            }
        }
    }
    None
}

#[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
fn read_raw_os_machine_id() -> Option<String> {
    None
}

/// Return true if a remote `BundleRecord` originated from this physical desktop — matching the
/// real hardware ID, any migrated previous random ID, or legacy bundles uploaded before `machine_id`
/// existed whose OS + hostname match this computer even if the user renamed it later.
pub fn is_bundle_from_current_machine(
    bundle: &BundleRecord,
    current_machine_id: &str,
    config: &SyncConfig,
    os_hostname: &str,
    current_os: OsKind,
) -> bool {
    if let Some(mid) = bundle
        .machine_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if mid == current_machine_id || config.previous_machine_ids.iter().any(|old| old == mid) {
            return true;
        }
        return false;
    }

    if bundle.source_os != current_os.as_str() {
        return false;
    }
    let display = effective_machine_name(config);
    bundle.machine_name.trim().eq_ignore_ascii_case(&display)
        || bundle.machine_name.trim().eq_ignore_ascii_case(os_hostname)
}

/// Ensure `config.machine_id` is initialized to the real hardware desktop ID (migrating any older
/// random `mach_...` ID into `previous_machine_ids`) and persisted to `config.toml` if updated.
pub fn ensure_persisted_machine_id(paths: &AppPaths, config: &mut SyncConfig) -> String {
    let hw = detect_hardware_machine_id();
    let (id, changed) = config.ensure_machine_id_with(hw.as_deref());
    if changed {
        let updated_id = id.clone();
        let prev_ids = config.previous_machine_ids.clone();
        let _ = update_config(paths, |latest| {
            latest.machine_id = Some(updated_id);
            for old in prev_ids {
                if !latest.previous_machine_ids.contains(&old) {
                    latest.previous_machine_ids.push(old);
                }
            }
        });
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

    #[test]
    fn hardware_machine_id_migration_recognizes_legacy_and_renamed_self_bundles() {
        use crate::models::{BundleProviderKind, BundleRecord};
        use chrono::Utc;

        let mut cfg = SyncConfig {
            machine_id: Some("mach_oldrandom123456".to_string()),
            machine_name: Some("MiPC".to_string()),
            ..Default::default()
        };

        let (hw_id, changed) = cfg.ensure_machine_id_with(Some("hw_abcdef0123456789"));
        assert!(changed);
        assert_eq!(hw_id, "hw_abcdef0123456789");
        assert_eq!(cfg.previous_machine_ids, vec!["mach_oldrandom123456"]);

        // Re-running with same hardware ID is a no-op.
        let (hw_id2, changed2) = cfg.ensure_machine_id_with(Some("hw_abcdef0123456789"));
        assert!(!changed2);
        assert_eq!(hw_id2, hw_id);

        let make_bundle = |mid: Option<&str>, name: &str, os: &str| BundleRecord {
            project_id: "proj_1".to_string(),
            project_name: "Demo".to_string(),
            git_remote: None,
            source_os: os.to_string(),
            machine_name: name.to_string(),
            machine_id: mid.map(ToString::to_string),
            created_at: Utc::now(),
            provider: BundleProviderKind::GithubRelease,
            is_public_link: false,
            total_size_bytes: 100,
            archive_sha256: "abc".to_string(),
            github: None,
            gofile: None,
            parts: Vec::new(),
        };

        // Matches migrated previous ID
        assert!(is_bundle_from_current_machine(
            &make_bundle(Some("mach_oldrandom123456"), "OLDNAME", "windows"),
            &hw_id,
            &cfg,
            "SAVIN",
            OsKind::Windows,
        ));
        // Matches legacy null machine_id with OS hostname even after renaming to "MiPC"
        assert!(is_bundle_from_current_machine(
            &make_bundle(None, "SAVIN", "windows"),
            &hw_id,
            &cfg,
            "SAVIN",
            OsKind::Windows,
        ));
        // Does NOT match another computer's real hardware ID
        assert!(!is_bundle_from_current_machine(
            &make_bundle(Some("hw_9999999999999999"), "MacBook", "macos"),
            &hw_id,
            &cfg,
            "SAVIN",
            OsKind::Windows,
        ));
    }

    #[test]
    fn security_path_url_and_redaction_helpers_reject_unsafe_inputs() {
        assert!(validate_safe_relative_path("brain/abc/plan.md").is_ok());
        assert!(validate_safe_relative_path("../escape.md").is_err());
        assert!(validate_safe_relative_path("/etc/passwd").is_err());
        assert!(validate_safe_relative_path(r"brain\abc\plan.md").is_err());
        assert!(validate_safe_relative_path("C:/Windows/win.ini").is_err());

        assert!(validate_single_filename("proj.tar.zst.part001").is_ok());
        assert!(validate_single_filename("../evil.tar.zst").is_err());
        assert!(validate_single_filename("dir/file.tar.zst").is_err());
        assert!(validate_single_filename("C:file.tar.zst").is_err());

        assert!(is_allowed_https_url("https://api.github.com/repos/a/b", &["api.github.com"]));
        assert!(is_allowed_https_url("https://store1.gofile.io/dl/x", &[".gofile.io"]));
        assert!(!is_allowed_https_url("http://store1.gofile.io/dl/x", &[".gofile.io"]));
        assert!(!is_allowed_https_url("https://evil.com/gofile.io/x", &[".gofile.io"]));
        assert!(!is_allowed_https_url("https://user:pass@github.com/a/b", &["github.com"]));

        let redacted = redact_sensitive_text("fatal: https://alice:s3cr3t@github.com/a/b.git");
        assert!(!redacted.contains("s3cr3t"));
        assert!(redacted.contains("https://***:***@github.com/a/b.git"));
    }
}
