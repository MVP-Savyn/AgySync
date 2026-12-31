use crate::error::{AgySyncError, Result};
use crate::models::SyncScopeConfig;
use globset::{Glob, GlobSet, GlobSetBuilder};

/// Mandatory exclusions enforced regardless of user configuration (hygiene, locks, secrets, caches).
pub const MANDATORY_EXCLUDES: &[&str] = &[
    "**/.system_generated/**",
    ".system_generated/**",
    "**/scratch/**",
    "scratch/**",
    "**/.tempmediaStorage/**",
    ".tempmediaStorage/**",
    "**/browser_sandbox/**",
    "browser_sandbox/**",
    "**/.user_uploaded/**",
    ".user_uploaded/**",
    "**/node_modules/**",
    "node_modules/**",
    "**/.git/**",
    ".git/**",
    "**/*.log",
    "*.log",
    "**/*.db-wal",
    "*.db-wal",
    "**/*.db-shm",
    "*.db-shm",
    "**/*.db-journal",
    "*.db-journal",
    "**/*.lock",
    "*.lock",
    "**/*.tmp",
    "*.tmp",
    "**/*.bak",
    "*.bak",
    "**/*.old",
    "*.old",
    "**/.DS_Store",
    ".DS_Store",
    "**/Thumbs.db",
    "Thumbs.db",
    "**/desktop.ini",
    "desktop.ini",
    "**/*credentials*",
    "*credentials*",
    "**/*token*",
    "*token*",
    "**/*auth*.json",
    "*auth*.json",
    "**/.env",
    ".env",
    "**/.env.*",
    ".env.*",
    "**/google_accounts.json",
    "google_accounts.json",
    "**/installation_id",
    "installation_id",
    "**/*.pem",
    "*.pem",
    "**/*.key",
    "*.key",
    "**/*.p12",
    "*.p12",
    "**/*.pfx",
    "*.pfx",
    "**/*.kdbx",
    "*.kdbx",
    "**/id_rsa*",
    "id_rsa*",
    "**/id_ed25519*",
    "id_ed25519*",
    "**/.npmrc",
    ".npmrc",
    "**/.netrc",
    ".netrc",
];

/// Text/context artifact extensions synced inside `brain/<uuid>/` when `sync_brain_media` is false.
const BRAIN_TEXT_EXTENSIONS: &[&str] = &[
    "md", "markdown", "json", "jsonl", "txt", "yaml", "yml", "toml", "html", "svg", "mermaid",
    "mmd", "csv",
];

/// Binary media extensions excluded from `brain/<uuid>/` by default.
const BRAIN_MEDIA_EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "webp", "gif", "bmp", "ico", "mp4", "mov", "webm", "avi", "mkv", "pdf",
    "zip", "tar", "gz", "7z", "db", "ldb", "ftz", "pma", "binarypb",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExclusionDecision {
    Include,
    Exclude(&'static str),
    ExcludeTooLarge { size_bytes: u64, max_bytes: u64 },
}

impl ExclusionDecision {
    pub fn is_included(&self) -> bool {
        matches!(self, Self::Include)
    }
}

/// Declarative file inclusion/exclusion engine backed by `globset`.
#[derive(Debug, Clone)]
pub struct ExclusionEngine {
    mandatory_globs: GlobSet,
    extra_globs: GlobSet,
    sync_brain_media: bool,
    max_file_size_bytes: u64,
}

impl ExclusionEngine {
    pub fn from_scope(scope: &SyncScopeConfig) -> Result<Self> {
        let mut mandatory_builder = GlobSetBuilder::new();
        for pat in MANDATORY_EXCLUDES {
            let glob = Glob::new(pat)
                .map_err(|e| AgySyncError::Config(format!("Invalid built-in glob '{pat}': {e}")))?;
            mandatory_builder.add(glob);
        }
        let mandatory_globs = mandatory_builder
            .build()
            .map_err(|e| AgySyncError::Config(format!("Failed to build mandatory globs: {e}")))?;

        let mut extra_builder = GlobSetBuilder::new();
        for pat in &scope.extra_excludes {
            let glob = Glob::new(pat)
                .map_err(|e| AgySyncError::Config(format!("Invalid exclude glob '{pat}': {e}")))?;
            extra_builder.add(glob);
        }
        let extra_globs = extra_builder
            .build()
            .map_err(|e| AgySyncError::Config(format!("Failed to build user globs: {e}")))?;

        Ok(Self {
            mandatory_globs,
            extra_globs,
            sync_brain_media: scope.sync_brain_media,
            max_file_size_bytes: scope.max_file_size_mb.saturating_mul(1024 * 1024),
        })
    }

    /// Evaluate whether a vault-relative forward-slash path (e.g. `brain/<uuid>/plan.md`)
    /// should be synced.
    pub fn evaluate(&self, vault_rel_path: &str, size_bytes: Option<u64>) -> ExclusionDecision {
        let normalized = vault_rel_path.replace('\\', "/");
        let lower = normalized.to_ascii_lowercase();

        // Check mandatory excludes (case-insensitive for Windows hygiene & secret filenames).
        if self.mandatory_globs.is_match(&normalized) || self.mandatory_globs.is_match(&lower) {
            return ExclusionDecision::Exclude("mandatory_exclusion");
        }

        if self.extra_globs.is_match(&normalized) || self.extra_globs.is_match(&lower) {
            return ExclusionDecision::Exclude("user_exclusion");
        }

        // Enforce strict brain/<uuid>/<root_file> policy to keep out caches and heavy binaries.
        if let Some(after_brain) = normalized.strip_prefix("brain/") {
            let parts: Vec<&str> = after_brain.split('/').collect();
            // Must be exactly `brain/<conversation-id>/<filename>` (depth 2 under brain/).
            if parts.len() != 2 {
                return ExclusionDecision::Exclude("brain_nested_dir");
            }
            let filename = parts[1];
            if filename.starts_with('.') {
                return ExclusionDecision::Exclude("brain_hidden_file");
            }
            if !self.sync_brain_media {
                let ext = filename
                    .rsplit_once('.')
                    .map(|(_, e)| e.to_ascii_lowercase());
                match ext.as_deref() {
                    Some(e) if BRAIN_TEXT_EXTENSIONS.contains(&e) => {}
                    Some(e) if BRAIN_MEDIA_EXTENSIONS.contains(&e) => {
                        return ExclusionDecision::Exclude("brain_binary_media");
                    }
                    _ => return ExclusionDecision::Exclude("brain_non_text_artifact"),
                }
            }
        }

        if let (Some(sz), max) = (size_bytes, self.max_file_size_bytes) {
            if max > 0 && sz > max {
                return ExclusionDecision::ExcludeTooLarge {
                    size_bytes: sz,
                    max_bytes: max,
                };
            }
        }

        ExclusionDecision::Include
    }
}

/// Generate `.gitignore` content placed inside `~/.agysync/vault/.gitignore`.
pub fn vault_gitignore_content() -> String {
    "\
# Generated by agysync — mandatory safety & hygiene exclusions
*.log
*.db-wal
*.db-shm
*.db-journal
*.lock
*.tmp
*.bak
*.old
.DS_Store
Thumbs.db
desktop.ini
**/.system_generated/
**/scratch/
**/.tempmediaStorage/
**/browser_sandbox/
**/.user_uploaded/
**/node_modules/
*credentials*
*token*
*auth*.json
.env
.env.*
google_accounts.json
installation_id
*.pem
*.key
*.p12
*.pfx
*.kdbx
id_rsa*
id_ed25519*
.npmrc
.netrc
"
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_temp_dirs_secrets_and_heavy_brain_media() {
        let engine = ExclusionEngine::from_scope(&SyncScopeConfig::default()).unwrap();

        assert!(engine
            .evaluate("brain/abc-123/implementation_plan.md", Some(4096))
            .is_included());
        assert!(engine
            .evaluate("brain/abc-123/plan.md.metadata.json", Some(512))
            .is_included());
        assert!(engine
            .evaluate("knowledge/rust_notes.md", Some(1024))
            .is_included());
        assert!(engine
            .evaluate("config/GEMINI.md", Some(2048))
            .is_included());

        // Excluded items
        assert!(!engine
            .evaluate("brain/abc-123/.system_generated/logs/transcript.jsonl", Some(100))
            .is_included());
        assert!(!engine
            .evaluate("brain/abc-123/scratch/edge_profile/Cache", Some(100))
            .is_included());
        assert!(!engine
            .evaluate("brain/abc-123/screenshot.png", Some(1024))
            .is_included());
        assert!(!engine
            .evaluate("knowledge/knowledge.lock", Some(0))
            .is_included());
        assert!(!engine
            .evaluate("config/oauth_creds.json", Some(500))
            .is_included());
        assert!(!engine
            .evaluate("config/my_credentials.json", Some(500))
            .is_included());
        assert!(!engine
            .evaluate("config/skills/node_modules/pkg/index.js", Some(500))
            .is_included());

        // Size limit check
        assert!(matches!(
            engine.evaluate("knowledge/huge.md", Some(30 * 1024 * 1024)),
            ExclusionDecision::ExcludeTooLarge { .. }
        ));

        // Private keys / dotfiles
        assert!(!engine.evaluate("config/server.pem", Some(128)).is_included());
        assert!(!engine.evaluate("config/id_ed25519", Some(128)).is_included());
        assert!(!engine.evaluate("config/.npmrc", Some(128)).is_included());

        // Case-insensitive extra_globs
        let scope = SyncScopeConfig {
            extra_excludes: vec!["**/*.pdf".to_string()],
            ..Default::default()
        };
        let custom_engine = ExclusionEngine::from_scope(&scope).unwrap();
        assert!(!custom_engine.evaluate("knowledge/REPORT.PDF", Some(100)).is_included());
    }

    #[test]
    fn allows_brain_media_when_opted_in() {
        let scope = SyncScopeConfig {
            sync_brain_media: true,
            ..Default::default()
        };
        let engine = ExclusionEngine::from_scope(&scope).unwrap();
        assert!(engine
            .evaluate("brain/abc-123/diagram.png", Some(50_000))
            .is_included());
    }
}
