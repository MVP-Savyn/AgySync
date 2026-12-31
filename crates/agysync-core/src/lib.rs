pub mod auth;
pub mod bundler;
pub mod config;
pub mod doctor;
pub mod error;
pub mod exclusions;
pub mod git_engine;
pub mod hooks;
pub mod locking;
pub mod logging;
pub mod manifest;
pub mod models;
pub mod opencode;
pub mod path_mapper;
pub mod projects;
pub mod providers;
pub mod queue;
pub mod sanitizer;
pub mod skill;
pub mod sqlite_sync;
pub mod sync_orchestrator;
pub mod vault_sync;

pub use auth::{
    complete_github_setup, resolve_active_token, resolve_active_token_or_recover,
    resolve_github_client_id, DeviceCodeResponse, DevicePollResult, EnsureRepoResult,
    GitHubAuthClient, GitHubUser, KeyringSecretStore, MemorySecretStore, SecretStore,
    FALLBACK_PUBLIC_GITHUB_CLIENT_ID,
};
pub use bundler::{
    archive_project_streaming, decompress_chunks_to_dir, extract_and_link_project,
    find_newer_local_files, recommended_zstd_threads, rewrite_antigravity_memory_paths,
    upsert_project_workspace_mapping, ArchiveOptions, ChunkArtifact, ChunkedArchive,
    ExtractOptions, ExtractOutcome, NewerLocalFile, StreamingChunkWriter, VerifiedChunkReader,
};
pub use config::{atomic_write_bytes, atomic_write_str, load_config, save_config, AppPaths};
pub use doctor::run_doctor;
pub use error::{AgySyncError, Result};
pub use exclusions::{vault_gitignore_content, ExclusionDecision, ExclusionEngine};
pub use git_engine::{CommitSummary, GitEngine, PullOutcome, PushOutcome};
pub use hooks::{are_hooks_installed, install_hooks, uninstall_hooks};
pub use locking::SyncLock;
pub use logging::{append_log, append_log_stderr, log_diagnostic, read_log_tail};
pub use manifest::{load_state, save_state, sha256_bytes, sha256_file};
pub use models::*;
pub use opencode::{
    discover_opencode_projects, export_opencode_db, import_opencode_db, is_opencode_detected,
    OpenCodeSyncOrchestrator,
};
pub use path_mapper::PathMapper;
pub use projects::{
    compute_stable_project_id, discover_projects, inspect_project_dir, ProjectDiscoveryOptions,
};
pub use providers::{
    commit_and_push_bundle_record, download_bundle_to_dir, load_transfers_manifest,
    parse_github_owner_repo, publish_project_bundle, save_transfers_manifest,
    select_provider_for_size, watch_downloads_for_file, BundleDownloadResult,
    GitHubReleasesClient, GofileClient, GofileDownloadOutcome, ProviderSelection, PublishOutcome,
    PublishRequest, GOFILE_PRIVACY_WARNING,
};
pub use queue::{
    cancel_upload_job, enqueue_all_dirty_projects, enqueue_project_upload,
    grant_gofile_consent_and_retry, has_active_uploads, load_dirty_projects, load_upload_queue,
    mark_project_dirty, mark_projects_dirty_from_hook_stdin, process_upload_queue,
    retry_upload_job, save_dirty_projects, save_upload_queue, spawn_detached_worker,
    QueueProcessSummary, WorkerEndpoints,
};
pub use sanitizer::{RedactionHit, SanitizeResult, Sanitizer};
pub use skill::{install_skill, is_skill_installed, render_agysync_skill_md, uninstall_skill};
pub use sqlite_sync::{
    export_conversation_summaries, import_conversation_summaries, snapshot_sqlite_wal_safe,
    ConversationSummaryRow, SqliteSyncStats,
};
pub use sync_orchestrator::SyncOrchestrator;
pub use vault_sync::{Clock, SystemClock, VaultSyncEngine};
