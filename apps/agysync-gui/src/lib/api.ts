import { invoke } from "@tauri-apps/api/core";
import { openUrl } from "@tauri-apps/plugin-opener";

/** Open an external URL only after verifying it uses strict `https://` and an allowed host (if specified). */
export async function openSafeHttpsUrl(
  rawUrl: string,
  allowedHostSuffixes?: string[]
): Promise<void> {
  let parsed: URL;
  try {
    parsed = new URL(rawUrl);
  } catch {
    throw new Error("Enlace externo no válido.");
  }
  if (parsed.protocol !== "https:" || parsed.username || parsed.password) {
    throw new Error("Por seguridad, solo se abren enlaces HTTPS válidos.");
  }
  if (allowedHostSuffixes && allowedHostSuffixes.length > 0) {
    const host = parsed.hostname.toLowerCase();
    const ok = allowedHostSuffixes.some((suffix) => {
      const s = suffix.toLowerCase();
      return s.startsWith(".") ? host === s.slice(1) || host.endsWith(s) : host === s;
    });
    if (!ok) {
      throw new Error(`Dominio no permitido: ${host}`);
    }
  }
  await openUrl(parsed.toString());
}

export type TrayHealth =
  | "synced"
  | "syncing"
  | "offline_queued"
  | "conflict_or_error"
  | "paused";

export type OsKind = "windows" | "linux" | "macos";

export type AppSessionKind = "antigravity" | "opencode";

export type BundleProviderKind = "github_release" | "gofile";

export type UploadJobStatus =
  | "pending"
  | "compressing"
  | "uploading"
  | "verifying"
  | "cleaning_old"
  | "awaiting_gofile_consent"
  | "done"
  | "failed"
  | "canceled";

export interface WorkspaceMapping {
  alias: string;
  local_path: string;
  project_id?: string | null;
  last_synced_sha256?: string | null;
  last_synced_at_unix_secs?: number | null;
}

export interface SyncScopeConfig {
  sync_knowledge: boolean;
  sync_brain_artifacts: boolean;
  sync_brain_media: boolean;
  sync_global_rules: boolean;
  sync_mcp_config: boolean;
  sync_annotations_and_titles: boolean;
  sync_conversation_summaries: boolean;
  sync_full_conversations_db: boolean;
  max_file_size_mb: number;
  max_db_size_mb: number;
  extra_excludes: string[];
}

export interface SanitizerConfig {
  enabled: boolean;
  placeholder: string;
  extra_patterns: string[];
}

export interface GitConfig {
  remote_url: string | null;
  repo_name: string;
  branch: string;
  auto_push: boolean;
}

export interface OpenCodeConfig {
  enabled: boolean;
  branch: string;
  config_dir_override: string | null;
  data_dir_override: string | null;
  sync_config: boolean;
  sync_sessions_db: boolean;
}

export interface AuthConfig {
  github_client_id: string | null;
  github_username: string | null;
  github_avatar_url: string | null;
}

export interface TransferConfig {
  auto_upload_on_close: boolean;
  auto_exit_after_uploads: boolean;
  github_single_limit_bytes: number;
  github_max_total_bytes: number;
  chunk_size_bytes: number;
  auto_gofile_over_limit: boolean;
  extra_bundle_excludes: string[];
}

export interface SyncConfig {
  schema_version: number;
  onboarding_completed: boolean;
  machine_id?: string | null;
  machine_name?: string | null;
  default_projects_dir: string | null;
  paused: boolean;
  autostart: boolean;
  gemini_dir_override: string | null;
  workspaces: WorkspaceMapping[];
  scope: SyncScopeConfig;
  sanitizer: SanitizerConfig;
  git: GitConfig;
  opencode: OpenCodeConfig;
  auth: AuthConfig;
  transfers: TransferConfig;
}

export interface ConflictRecord {
  relative_path: string;
  conflict_copy_path: string;
  detected_at: string;
  source_os: string;
  resolved: boolean;
}

export interface SyncState {
  schema_version: number;
  last_sync_at: string | null;
  pending_remote_push: boolean;
  last_error: string | null;
  health: TrayHealth;
  manifest: Record<string, { sha256: string; size: number; modified_unix_secs: number }>;
  conflicts: ConflictRecord[];
}

export interface CommitSummary {
  hash: string;
  timestamp: string;
  message: string;
}

export interface BundlePart {
  index: number;
  filename: string;
  asset_id: number | null;
  download_url: string | null;
  size: number;
  sha256: string;
}

export interface GithubBundleRef {
  release_id: number;
  release_tag: string;
}

export interface GofileBundleRef {
  download_page: string;
  folder_id: string;
  file_id: string;
  guest_token: string;
}

export interface BundleRecord {
  project_id: string;
  project_name: string;
  git_remote: string | null;
  source_os: OsKind;
  machine_name: string;
  machine_id?: string | null;
  created_at: string;
  provider: BundleProviderKind;
  is_public_link: boolean;
  total_size_bytes: number;
  archive_sha256: string;
  github: GithubBundleRef | null;
  gofile: GofileBundleRef | null;
  parts: BundlePart[];
}

export interface DiscoveredProject {
  project_id: string;
  name: string;
  local_path: string;
  is_git_repo: boolean;
  git_remote: string | null;
  git_head_sha: string | null;
  has_local_changes: boolean;
  latest_mtime_unix_secs: number;
  estimated_source_bytes: number;
  alias: string | null;
  synced_bundle_sha256?: string | null;
}

export interface UploadJob {
  job_id: string;
  session?: AppSessionKind;
  project_id: string;
  project_name: string;
  local_path: string;
  status: UploadJobStatus;
  preferred_provider: BundleProviderKind | null;
  gofile_consent_granted: boolean;
  total_bytes: number;
  bytes_processed: number;
  total_parts: number;
  parts_uploaded: number;
  speed_bytes_per_sec: number;
  retries: number;
  created_at: string;
  updated_at: string;
  last_error: string | null;
}

export interface UploadQueueFile {
  schema_version: number;
  jobs: UploadJob[];
}

export interface MachineRecord {
  machine_id: string;
  machine_name: string;
  os: OsKind | string;
  last_seen_at: string;
  project_ids: string[];
}

export interface ProjectsOverview {
  current_os: OsKind;
  current_machine_id: string;
  current_machine_name: string;
  current_os_hostname: string;
  self_machine_ids: string[];
  machines: MachineRecord[];
  projects: DiscoveredProject[];
  remote_bundles: BundleRecord[];
  upload_queue: UploadQueueFile;
  dirty_project_ids: string[];
  active_uploads: boolean;
  gofile_privacy_warning: string;
}

export interface NewerLocalFile {
  relative_path: string;
  local_mtime_unix_secs: number;
  bundle_created_unix_secs: number;
}

export type ExtractOutcome =
  | {
      status: "needs_confirmation";
      dest_dir: string;
      newer_files: NewerLocalFile[];
    }
  | {
      status: "extracted";
      dest_dir: string;
      files_applied: number;
      preserved_dep_dirs: string[];
      backup_dir: string | null;
      rewritten_memory_files: number;
      linked_workspace_alias: string;
    };

export type RestoreBundleResponse =
  | {
      kind: "outcome";
      outcome: ExtractOutcome;
    }
  | {
      kind: "needs_browser_fallback";
      download_page: string;
      expected_filename: string;
      reason: string;
    };

export interface SessionQueueEvent {
  session: AppSessionKind;
  queue: UploadQueueFile;
}

export interface DashboardSnapshot {
  active_session: AppSessionKind;
  opencode_detected: boolean;
  config: SyncConfig;
  state: SyncState;
  authenticated: boolean;
  github_avatar_url: string | null;
  hooks_installed: boolean;
  skill_installed: boolean;
  antigravity_detected: boolean;
  onboarding_needed: boolean;
  suggested_projects_dir: string;
  suggested_machine_name: string;
  gemini_dir: string;
  vault_dir: string;
  has_baked_client_id: boolean;
  recent_commits: CommitSummary[];
  active_uploads: boolean;
  upload_queue: UploadQueueFile;
  dirty_projects_count: number;
}

export type OnboardingAuthStart =
  | {
      mode: "browser_loopback";
      authorize_url: string;
    }
  | {
      mode: "device_flow";
      authorize_url: string;
      user_code: string;
      device_code: string;
      interval: number;
    };

export interface OnboardingAuthEvent {
  ok: boolean;
  username: string | null;
  canceled: boolean;
  error: string | null;
}

export interface OnboardingDevicePoll {
  status: "authorized" | "pending" | "slow_down" | "expired" | "access_denied";
  username: string | null;
  interval_secs: number | null;
}

export interface OnboardingAntigravityCheck {
  detected: boolean;
  path: string;
}

export interface OnboardingIntegrationResult {
  hooks_installed: boolean;
  skill_installed: boolean;
}

export interface SyncReport {
  copied: number;
  updated: number;
  deleted: number;
  skipped: number;
  redacted_files: number;
  conflicts: ConflictRecord[];
  warnings: string[];
  pending_remote_push: boolean;
  completed_at: string | null;
}

export interface DeviceCodeResponse {
  device_code: string;
  user_code: string;
  verification_uri: string;
  expires_in: number;
  interval: number;
}

export interface ResolvedGitHubLink {
  url: string;
  is_pages: boolean;
  is_private: boolean;
}

export interface EnsureRepoResult {
  owner: string;
  name: string;
  clone_url: string;
  private: boolean;
  created: boolean;
}

export interface DevicePollStatus {
  status: "authorized" | "pending" | "slow_down" | "expired" | "access_denied";
  repo: EnsureRepoResult | null;
  interval_secs: number | null;
}

export interface DoctorCheck {
  name: string;
  ok: boolean;
  detail: string;
}

export interface DoctorReport {
  healthy: boolean;
  checks: DoctorCheck[];
}

export const api = {
  getSnapshot: (session: AppSessionKind = "antigravity") =>
    invoke<DashboardSnapshot>("get_dashboard_snapshot", { session }),
  saveConfig: (config: SyncConfig) =>
    invoke<SyncConfig>("save_sync_config", { config }),
  syncNow: (session: AppSessionKind = "antigravity") =>
    invoke<SyncReport>("trigger_sync_now", { session }),
  togglePause: () => invoke<boolean>("toggle_pause"),
  installHooks: () => invoke<string>("install_agysync_hooks"),
  uninstallHooks: () => invoke<boolean>("uninstall_agysync_hooks"),
  installSkill: () => invoke<string>("install_agysync_skill"),
  uninstallSkill: () => invoke<boolean>("uninstall_agysync_skill"),
  runDoctor: () => invoke<DoctorReport>("run_environment_doctor"),
  startDeviceLogin: (clientIdOverride: string | null) =>
    invoke<DeviceCodeResponse>("start_github_device_login", {
      clientIdOverride,
    }),
  pollDeviceLogin: (deviceCode: string) =>
    invoke<DevicePollStatus>("poll_github_device_login", { deviceCode }),
  connectWithPat: (token: string) =>
    invoke<EnsureRepoResult>("connect_with_pat", { token }),
  connectWithGhCli: () => invoke<EnsureRepoResult>("connect_with_gh_cli"),
  disconnectGitHub: () => invoke<void>("disconnect_github"),
  resolveConflict: (
    relativePath: string,
    conflictCopyPath: string,
    strategy: "keep_main" | "use_conflict" | "keep_both",
    session: AppSessionKind = "antigravity"
  ) =>
    invoke<void>("resolve_conflict_item", {
      session,
      relativePath,
      conflictCopyPath,
      strategy,
    }),
  resolveAllConflicts: (
    strategy: "keep_main" | "use_conflict" | "keep_both",
    session: AppSessionKind = "antigravity"
  ) =>
    invoke<number>("resolve_all_conflicts", {
      session,
      strategy,
    }),

  // Project transfer & detached background queue
  getProjectsOverview: (session: AppSessionKind = "antigravity") =>
    invoke<ProjectsOverview>("get_projects_overview", { session }),
  refreshRemoteTransfers: (session: AppSessionKind = "antigravity") =>
    invoke<ProjectsOverview>("refresh_remote_transfers", { session }),
  enqueueProjectUpload: (
    projectId: string,
    preferredProvider: BundleProviderKind | null,
    gofileConsentGranted: boolean,
    session: AppSessionKind = "antigravity"
  ) =>
    invoke<UploadJob>("enqueue_project_upload", {
      session,
      projectId,
      preferredProvider,
      gofileConsentGranted,
    }),
  enqueueAllProjectsUpload: (
    onlyModified: boolean,
    session: AppSessionKind = "antigravity"
  ) =>
    invoke<UploadJob[]>("enqueue_all_projects_upload", { session, onlyModified }),
  getUploadQueueStatus: (session: AppSessionKind = "antigravity") =>
    invoke<UploadQueueFile>("get_upload_queue_status", { session }),
  cancelUploadJob: (
    jobId: string,
    session: AppSessionKind = "antigravity"
  ) => invoke<boolean>("cancel_upload_job_cmd", { session, jobId }),
  cancelAllUploadJobs: (session: AppSessionKind = "antigravity") =>
    invoke<number>("cancel_all_upload_jobs_cmd", { session }),
  dismissUploadJob: (
    jobId: string,
    session: AppSessionKind = "antigravity"
  ) => invoke<boolean>("dismiss_upload_job_cmd", { session, jobId }),
  retryUploadJob: (
    jobId: string,
    gofileConsentGranted: boolean,
    session: AppSessionKind = "antigravity"
  ) =>
    invoke<boolean>("retry_upload_job_cmd", {
      session,
      jobId,
      gofileConsentGranted,
    }),
  setDefaultProjectsDir: (dir: string) =>
    invoke<string>("set_default_projects_dir", { dir }),
  openLocalFolder: (path: string) =>
    invoke<void>("open_local_folder", { path }),
  resolveProjectGitHubUrl: (gitRemote: string) =>
    invoke<ResolvedGitHubLink>("resolve_project_github_url", { gitRemote }),
  remapProjectLocation: (
    projectId: string,
    projectName: string,
    newPath: string,
    session: AppSessionKind = "antigravity"
  ) =>
    invoke<ProjectsOverview>("remap_project_location", {
      session,
      projectId,
      projectName,
      newPath,
    }),
  downloadAndRestoreBundle: (
    projectId: string,
    sourceOs: OsKind,
    destDir: string,
    forceOverwrite: boolean,
    createBackup: boolean,
    session: AppSessionKind = "antigravity"
  ) =>
    invoke<RestoreBundleResponse>("download_and_restore_bundle", {
      session,
      projectId,
      sourceOs,
      destDir,
      forceOverwrite,
      createBackup,
    }),
  restoreBundleFromLocalFile: (
    projectId: string,
    sourceOs: OsKind,
    localArchivePath: string,
    destDir: string,
    forceOverwrite: boolean,
    createBackup: boolean,
    session: AppSessionKind = "antigravity"
  ) =>
    invoke<ExtractOutcome>("restore_bundle_from_local_file", {
      session,
      projectId,
      sourceOs,
      localArchivePath,
      destDir,
      forceOverwrite,
      createBackup,
    }),
  setAutoExitAfterUploads: (enabled: boolean) =>
    invoke<boolean>("set_auto_exit_after_uploads", { enabled }),

  // First-run onboarding wizard
  startOnboardingGitHubLogin: (forceBrowserPrompt = false) =>
    invoke<OnboardingAuthStart>("start_onboarding_github_login", {
      forceBrowserPrompt,
    }),
  cancelOnboardingGitHubLogin: () =>
    invoke<void>("cancel_onboarding_github_login"),
  pollOnboardingDeviceAuth: (deviceCode: string) =>
    invoke<OnboardingDevicePoll>("poll_onboarding_device_auth", { deviceCode }),
  onboardingCheckAntigravity: (customGeminiDir: string | null) =>
    invoke<OnboardingAntigravityCheck>("onboarding_check_antigravity", {
      customGeminiDir,
    }),
  onboardingSetupGitHubStorage: () =>
    invoke<EnsureRepoResult>("onboarding_setup_github_storage"),
  onboardingActivateIntegration: () =>
    invoke<OnboardingIntegrationResult>("onboarding_activate_integration"),
  setPermanentMachineName: (machineName: string) =>
    invoke<string>("set_permanent_machine_name", { machineName }),
  archiveMachine: (
    machineId: string,
    session: AppSessionKind = "antigravity"
  ) => invoke<ProjectsOverview>("archive_machine", { session, machineId }),
  completeOnboarding: (defaultProjectsDir: string, machineName: string | null) =>
    invoke<DashboardSnapshot>("complete_onboarding", {
      defaultProjectsDir,
      machineName,
    }),
};
