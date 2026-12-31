use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

/// Isolated sync session target: Antigravity (`main` branch) or OpenCode (`OpenSync` branch).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash, Serialize, Deserialize)]
pub enum AppSessionKind {
    #[default]
    #[serde(rename = "antigravity")]
    Antigravity,
    #[serde(rename = "opencode", alias = "open_code")]
    OpenCode,
}

impl AppSessionKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Antigravity => "antigravity",
            Self::OpenCode => "opencode",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Antigravity => "Antigravity",
            Self::OpenCode => "OpenCode",
        }
    }

    pub fn release_prefix(self) -> &'static str {
        match self {
            Self::Antigravity => "bundle",
            Self::OpenCode => "opensync-bundle",
        }
    }
}

/// Operating system target used for deterministic path translation and metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OsKind {
    Windows,
    Linux,
    MacOs,
}

impl OsKind {
    pub fn current() -> Self {
        if cfg!(target_os = "windows") {
            Self::Windows
        } else if cfg!(target_os = "macos") {
            Self::MacOs
        } else {
            Self::Linux
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Windows => "windows",
            Self::Linux => "linux",
            Self::MacOs => "macos",
        }
    }

    pub fn path_separator(self) -> char {
        match self {
            Self::Windows => '\\',
            Self::Linux | Self::MacOs => '/',
        }
    }
}

/// Maps a portable workspace alias (`{{AGY_WS:<alias>}}`) and optional stable `project_id`
/// (`{{AGY_PROJ:<project_id>}}`) to a local directory path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceMapping {
    pub alias: String,
    pub local_path: PathBuf,
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub last_synced_sha256: Option<String>,
    #[serde(default)]
    pub last_synced_at_unix_secs: Option<i64>,
}

/// Declarative synchronization scope controlling exactly what is synced to the Vault.
/// Defaults are tuned so the agent retains everything needed to resume work on another OS
/// without bloating Git with temporary caches, logs, or multi-hundred-MB media/DB dumps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SyncScopeConfig {
    pub sync_knowledge: bool,
    pub sync_brain_artifacts: bool,
    pub sync_brain_media: bool,
    pub sync_global_rules: bool,
    pub sync_mcp_config: bool,
    pub sync_annotations_and_titles: bool,
    pub sync_conversation_summaries: bool,
    pub sync_full_conversations_db: bool,
    pub max_file_size_mb: u64,
    pub max_db_size_mb: u64,
    pub extra_excludes: Vec<String>,
}

impl Default for SyncScopeConfig {
    fn default() -> Self {
        Self {
            sync_knowledge: true,
            sync_brain_artifacts: true,
            sync_brain_media: false,
            sync_global_rules: true,
            sync_mcp_config: false,
            sync_annotations_and_titles: true,
            sync_conversation_summaries: true,
            sync_full_conversations_db: false,
            max_file_size_mb: 25,
            max_db_size_mb: 15,
            extra_excludes: Vec::new(),
        }
    }
}

/// Declarative secret redaction settings applied strictly on Vault copies (never live files).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SanitizerConfig {
    pub enabled: bool,
    pub placeholder: String,
    pub extra_patterns: Vec<String>,
}

impl Default for SanitizerConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            placeholder: "[REDACTED_BY_AGYSYNC]".to_string(),
            extra_patterns: Vec::new(),
        }
    }
}

/// Git repository and sync behavior configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GitConfig {
    pub remote_url: Option<String>,
    pub repo_name: String,
    pub branch: String,
    pub auto_push: bool,
}

impl Default for GitConfig {
    fn default() -> Self {
        Self {
            remote_url: None,
            repo_name: "antigravity-memory-sync".to_string(),
            branch: "main".to_string(),
            auto_push: true,
        }
    }
}

/// Distributable GitHub OAuth / account configuration (secrets are stored in OS keyring, never here).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct AuthConfig {
    /// Optional runtime override for GitHub OAuth App Client ID (public, no secret).
    /// When omitted, `option_env!("AGYSYNC_GITHUB_CLIENT_ID")` baked at release build time is used.
    pub github_client_id: Option<String>,
    pub github_username: Option<String>,
    pub github_avatar_url: Option<String>,
}

/// Project bundle transfer policy, size thresholds, and background worker settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TransferConfig {
    /// Max size for a single GitHub Release asset (default: 2 GiB).
    pub github_single_limit_bytes: u64,
    /// Chunk size when partitioning bundles > 2 GiB (default: 1,900 MiB).
    pub chunk_size_bytes: u64,
    /// Max total size for GitHub Releases before recommending Gofile (default: 10 GB).
    pub github_max_total_bytes: u64,
    /// Automatically proceed with Gofile when > 10 GB (false = require explicit user confirmation).
    pub auto_gofile_over_limit: bool,
    /// Automatically enqueue dirty projects and spawn detached worker on Antigravity stop/close.
    pub auto_upload_on_close: bool,
    /// Exit tray automatically after all active uploads finish when window was closed.
    pub auto_exit_after_uploads: bool,
    /// Additional glob/directory patterns excluded when archiving projects.
    pub extra_bundle_excludes: Vec<String>,
}

impl Default for TransferConfig {
    fn default() -> Self {
        Self {
            github_single_limit_bytes: 2 * 1024 * 1024 * 1024, // 2 GiB
            chunk_size_bytes: 1_900 * 1024 * 1024,             // 1,900 MiB (~1.90 GiB)
            github_max_total_bytes: 10_000_000_000,            // 10 GB
            auto_gofile_over_limit: false,
            auto_upload_on_close: true,
            auto_exit_after_uploads: false,
            extra_bundle_excludes: Vec::new(),
        }
    }
}

/// OpenCode synchronization settings targeting the isolated `OpenSync` branch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct OpenCodeConfig {
    pub enabled: bool,
    pub branch: String,
    pub config_dir_override: Option<PathBuf>,
    pub data_dir_override: Option<PathBuf>,
    pub sync_config: bool,
    pub sync_sessions_db: bool,
}

impl Default for OpenCodeConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            branch: "OpenSync".to_string(),
            config_dir_override: None,
            data_dir_override: None,
            sync_config: true,
            sync_sessions_db: true,
        }
    }
}

/// Root configuration persisted at `~/.agysync/config.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SyncConfig {
    pub schema_version: u32,
    pub onboarding_completed: bool,
    #[serde(default)]
    pub machine_id: Option<String>,
    #[serde(default)]
    pub previous_machine_ids: Vec<String>,
    #[serde(default)]
    pub machine_name: Option<String>,
    pub default_projects_dir: Option<PathBuf>,
    pub paused: bool,
    pub autostart: bool,
    pub gemini_dir_override: Option<PathBuf>,
    pub workspaces: Vec<WorkspaceMapping>,
    pub scope: SyncScopeConfig,
    pub sanitizer: SanitizerConfig,
    pub git: GitConfig,
    pub auth: AuthConfig,
    pub transfers: TransferConfig,
    pub opencode: OpenCodeConfig,
}

impl Default for SyncConfig {
    fn default() -> Self {
        Self {
            schema_version: 1,
            onboarding_completed: false,
            machine_id: None,
            previous_machine_ids: Vec::new(),
            machine_name: None,
            default_projects_dir: None,
            paused: false,
            autostart: false,
            gemini_dir_override: None,
            workspaces: Vec::new(),
            scope: SyncScopeConfig::default(),
            sanitizer: SanitizerConfig::default(),
            git: GitConfig::default(),
            auth: AuthConfig::default(),
            transfers: TransferConfig::default(),
            opencode: OpenCodeConfig::default(),
        }
    }
}

impl SyncConfig {
    /// Return the Git branch associated with the given sync session (`main` or `OpenSync`).
    pub fn branch_for(&self, session: AppSessionKind) -> &str {
        match session {
            AppSessionKind::Antigravity => &self.git.branch,
            AppSessionKind::OpenCode => &self.opencode.branch,
        }
    }
    /// Returns true if the user already completed onboarding or has a valid pre-existing setup.
    pub fn has_completed_or_valid_setup(&self, authenticated: bool) -> bool {
        self.onboarding_completed || (authenticated && self.git.remote_url.is_some())
    }

    /// Ensure this machine has a stable persistent identifier, preferring the real OS hardware ID
    /// (`hw_<16hex>`) when available and recording any previous random `mach_<16hex>` ID for
    /// seamless migration without duplicating this computer in `transfers.json`.
    /// Returns `(machine_id, was_updated)`.
    pub fn ensure_machine_id_with(&mut self, hardware_id: Option<&str>) -> (String, bool) {
        if let Some(hw) = hardware_id.map(str::trim).filter(|s| !s.is_empty()) {
            if self.machine_id.as_deref().map(str::trim) == Some(hw) {
                return (hw.to_string(), false);
            }
            if let Some(prev) = self
                .machine_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty() && *s != hw)
            {
                if !self.previous_machine_ids.iter().any(|p| p == prev) {
                    self.previous_machine_ids.push(prev.to_string());
                }
            }
            self.machine_id = Some(hw.to_string());
            return (hw.to_string(), true);
        }

        if let Some(existing) = self.machine_id.as_deref() {
            let trimmed = existing.trim();
            if !trimmed.is_empty() {
                return (trimmed.to_string(), false);
            }
        }
        let raw = uuid::Uuid::new_v4().simple().to_string();
        let id = format!("mach_{}", &raw[..16]);
        self.machine_id = Some(id.clone());
        (id, true)
    }

    /// Ensure this machine has a stable persistent identifier.
    pub fn ensure_machine_id(&mut self) -> (String, bool) {
        self.ensure_machine_id_with(None)
    }
}

/// Hash & metadata entry stored in `~/.agysync/state.json` to distinguish new files from deletions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestEntry {
    pub sha256: String,
    pub size: u64,
    pub modified_unix_secs: i64,
}

/// Recorded conflict kept safely alongside the winning file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConflictRecord {
    pub relative_path: String,
    pub conflict_copy_path: String,
    pub detected_at: DateTime<Utc>,
    pub source_os: String,
    pub resolved: bool,
}

/// Health state reflected in System Tray icon and CLI status output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum TrayHealth {
    #[default]
    Synced,
    Syncing,
    OfflineQueued,
    ConflictOrError,
    Paused,
}

/// Persistent sync state stored at `~/.agysync/state.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SyncState {
    pub schema_version: u32,
    pub last_sync_at: Option<DateTime<Utc>>,
    pub pending_remote_push: bool,
    pub last_error: Option<String>,
    pub health: TrayHealth,
    pub manifest: BTreeMap<String, ManifestEntry>,
    pub conflicts: Vec<ConflictRecord>,
}

impl Default for SyncState {
    fn default() -> Self {
        Self {
            schema_version: 1,
            last_sync_at: None,
            pending_remote_push: false,
            last_error: None,
            health: TrayHealth::Synced,
            manifest: BTreeMap::new(),
            conflicts: Vec::new(),
        }
    }
}

/// Direction of a synchronization run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SyncDirection {
    Push,
    Pull,
    Both,
}

/// Structured summary returned by sync operations (used by CLI JSON output and Tauri GUI).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SyncReport {
    pub copied: usize,
    pub updated: usize,
    pub deleted: usize,
    pub skipped: usize,
    pub redacted_files: usize,
    pub conflicts: Vec<ConflictRecord>,
    pub warnings: Vec<String>,
    pub pending_remote_push: bool,
    pub completed_at: Option<DateTime<Utc>>,
}

/// Individual diagnostic check returned by `doctor`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorCheck {
    pub name: String,
    pub ok: bool,
    pub detail: String,
}

/// Full environment health report returned by `doctor`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct DoctorReport {
    pub healthy: bool,
    pub checks: Vec<DoctorCheck>,
}

// ============================================================================
// Project Transfer & Hybrid Storage Contracts (v2 Extension)
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BundleProviderKind {
    GithubRelease,
    Gofile,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GithubBundleRef {
    pub release_id: u64,
    pub release_tag: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GofileBundleRef {
    pub download_page: String,
    pub folder_id: String,
    pub file_id: String,
    pub guest_token: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundlePart {
    pub index: usize,
    pub filename: String,
    #[serde(default)]
    pub asset_id: Option<u64>,
    #[serde(default)]
    pub download_url: Option<String>,
    pub size: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundleRecord {
    pub project_id: String,
    pub project_name: String,
    #[serde(default)]
    pub git_remote: Option<String>,
    pub source_os: String,
    pub machine_name: String,
    #[serde(default)]
    pub machine_id: Option<String>,
    pub created_at: DateTime<Utc>,
    pub provider: BundleProviderKind,
    pub is_public_link: bool,
    pub total_size_bytes: u64,
    pub archive_sha256: String,
    #[serde(default)]
    pub github: Option<GithubBundleRef>,
    #[serde(default)]
    pub gofile: Option<GofileBundleRef>,
    pub parts: Vec<BundlePart>,
}

impl BundleRecord {
    /// Canonical retention key `{project_id}:{source_os}` enforcing per-OS isolation.
    pub fn retention_key(project_id: &str, source_os: &str) -> String {
        format!("{project_id}:{source_os}")
    }
}

/// Registered computer profile synced inside `vault/transfers.json` so every machine knows
/// every other computer's permanent name, OS, and which projects live on it (even if downloaded
/// rather than uploaded from that machine).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineRecord {
    pub machine_id: String,
    pub machine_name: String,
    pub os: String,
    pub last_seen_at: DateTime<Utc>,
    #[serde(default)]
    pub project_ids: BTreeSet<String>,
}

/// Shared transfer registry persisted at `~/.agysync/vault/transfers.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TransfersManifest {
    pub schema_version: u32,
    pub bundles: BTreeMap<String, BundleRecord>,
    #[serde(default)]
    pub machines: BTreeMap<String, MachineRecord>,
    #[serde(default)]
    pub archived_machine_ids: std::collections::BTreeSet<String>,
}

impl Default for TransfersManifest {
    fn default() -> Self {
        Self {
            schema_version: 1,
            bundles: BTreeMap::new(),
            machines: BTreeMap::new(),
            archived_machine_ids: std::collections::BTreeSet::new(),
        }
    }
}

/// Discovered local project tracked by Antigravity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredProject {
    pub project_id: String,
    pub name: String,
    pub local_path: PathBuf,
    pub is_git_repo: bool,
    pub git_remote: Option<String>,
    pub git_head_sha: Option<String>,
    pub has_local_changes: bool,
    pub latest_mtime_unix_secs: i64,
    pub estimated_source_bytes: u64,
    pub alias: Option<String>,
    #[serde(default)]
    pub synced_bundle_sha256: Option<String>,
}

/// Dirty project marker stored in `~/.agysync/dirty_projects.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirtyProjectEntry {
    pub project_id: String,
    pub project_name: String,
    pub local_path: PathBuf,
    pub marked_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct DirtyProjectsFile {
    pub schema_version: u32,
    pub projects: BTreeMap<String, DirtyProjectEntry>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UploadJobStatus {
    Pending,
    Compressing,
    Uploading,
    Verifying,
    CleaningOld,
    AwaitingGofileConsent,
    Done,
    Failed,
    Canceled,
}

impl UploadJobStatus {
    pub fn is_active(self) -> bool {
        matches!(
            self,
            Self::Pending
                | Self::Compressing
                | Self::Uploading
                | Self::Verifying
                | Self::CleaningOld
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UploadJob {
    pub job_id: String,
    #[serde(default)]
    pub session: AppSessionKind,
    pub project_id: String,
    pub project_name: String,
    pub local_path: PathBuf,
    pub status: UploadJobStatus,
    pub preferred_provider: Option<BundleProviderKind>,
    pub gofile_consent_granted: bool,
    pub total_bytes: u64,
    pub bytes_processed: u64,
    pub total_parts: usize,
    pub parts_uploaded: usize,
    pub speed_bytes_per_sec: u64,
    pub retries: u32,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UploadQueueFile {
    pub schema_version: u32,
    pub jobs: Vec<UploadJob>,
}

impl Default for UploadQueueFile {
    fn default() -> Self {
        Self {
            schema_version: 1,
            jobs: Vec::new(),
        }
    }
}
