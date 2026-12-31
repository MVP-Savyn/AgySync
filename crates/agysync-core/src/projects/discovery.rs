use crate::config::AppPaths;
use crate::error::{AgySyncError, Result};
use crate::manifest::sha256_bytes;
use crate::models::{DiscoveredProject, SyncConfig, TransfersManifest, WorkspaceMapping};
use crate::sqlite_sync::SUMMARIES_DB_NAME;
use ignore::WalkBuilder;
use regex::Regex;
use rusqlite::{Connection, OpenFlags};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::{Duration, UNIX_EPOCH};
use uuid::Uuid;
use walkdir::WalkDir;

#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Directories ignored when estimating project size or checking latest local modification time.
pub const DEFAULT_EXCLUDED_PROJECT_DIRS: &[&str] = &[
    "node_modules",
    "target",
    ".venv",
    "venv",
    "__pycache__",
    "dist",
    "build",
    ".next",
    ".nuxt",
    ".svelte-kit",
    ".cache",
    ".pytest_cache",
    ".mypy_cache",
    "obj",
    ".gradle",
    "Pods",
    "DerivedData",
];

#[derive(Debug, Clone, Default)]
pub struct ProjectDiscoveryOptions {
    pub current_os: Option<String>,
    pub extra_excludes: Vec<String>,
}

/// Discover all local Antigravity projects by inspecting:
/// 1. Configured `config.workspaces`
/// 2. `conversation_summaries.db` (`workspace_uris`, read-only WAL-safe)
/// 3. `brain/` and `knowledge/` text/metadata files (`file:///` URIs & explicit workspace roots)
///
/// Deduplicates by canonical path and computes a stable `project_id` + local modification status.
pub fn discover_projects(
    paths: &AppPaths,
    config: &SyncConfig,
    transfers: Option<&TransfersManifest>,
    opts: &ProjectDiscoveryOptions,
) -> Result<Vec<DiscoveredProject>> {
    let effective = paths.with_config_overrides(config);
    let mut candidate_paths: BTreeSet<PathBuf> = BTreeSet::new();

    let container_norm = config
        .default_projects_dir
        .as_ref()
        .filter(|p| p.is_dir())
        .map(|p| normalize_existing_dir(p));

    // 1. Explicitly configured workspaces (skip container root if it only holds sub-projects)
    for ws in &config.workspaces {
        if ws.local_path.is_dir() {
            let norm = normalize_existing_dir(&ws.local_path);
            if container_norm.as_ref() == Some(&norm) && !norm.join(".git").exists() {
                continue;
            }
            candidate_paths.insert(norm);
        }
    }

    // 1b. Scan direct project subdirectories inside `default_projects_dir` (e.g. D:\PROJECTS\*)
    if let Some(container) = &container_norm {
        if let Ok(entries) = fs::read_dir(container) {
            for entry in entries.flatten() {
                let p = entry.path();
                if !p.is_dir() {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().to_string();
                if name.starts_with('.')
                    || DEFAULT_EXCLUDED_PROJECT_DIRS
                        .iter()
                        .any(|d| d.eq_ignore_ascii_case(&name))
                {
                    continue;
                }
                if is_reasonable_project_dir(&p, &effective) && looks_like_project_root(&p) {
                    candidate_paths.insert(normalize_existing_dir(&p));
                }
            }
        }
    }

    // 2. Workspace URIs from conversation_summaries.db (read-only)
    let summaries_db = effective.antigravity_dir.join(SUMMARIES_DB_NAME);
    if summaries_db.is_file() {
        for p in extract_paths_from_summaries_db(&summaries_db) {
            if p.is_dir() && is_reasonable_project_dir(&p, &effective) {
                candidate_paths.insert(normalize_existing_dir(&p));
            }
        }
    }

    // 3. References in brain/ root artifacts and knowledge/
    for dir in [
        effective.antigravity_dir.join("knowledge"),
        effective.antigravity_dir.join("brain"),
    ] {
        if dir.is_dir() {
            for p in extract_project_roots_from_memory(&dir, &effective) {
                if p.is_dir() && is_reasonable_project_dir(&p, &effective) {
                    candidate_paths.insert(normalize_existing_dir(&p));
                }
            }
        }
    }

    inspect_candidate_dirs(candidate_paths, config, transfers, opts)
}

/// Inspect a set of candidate project directories in parallel, deduplicate by stable `project_id`,
/// and sort by local modifications then name. Shared between Antigravity and OpenCode discovery.
pub(crate) fn inspect_candidate_dirs(
    candidate_paths: BTreeSet<PathBuf>,
    config: &SyncConfig,
    transfers: Option<&TransfersManifest>,
    opts: &ProjectDiscoveryOptions,
) -> Result<Vec<DiscoveredProject>> {
    let current_os = opts
        .current_os
        .as_deref()
        .unwrap_or_else(|| crate::models::OsKind::current().as_str());

    // Inspect discovered project directories in parallel (bounded concurrency) for crisp UI speed.
    let dirs: Vec<PathBuf> = candidate_paths.into_iter().collect();
    let max_workers = std::thread::available_parallelism()
        .map(|n| n.get().clamp(2, 6))
        .unwrap_or(4);
    let chunk_size = dirs.len().div_ceil(max_workers).max(1);

    let mut inspected: Vec<DiscoveredProject> = Vec::with_capacity(dirs.len());
    std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for chunk in dirs.chunks(chunk_size) {
            let workspaces = &config.workspaces;
            let extra_excludes = &opts.extra_excludes;
            handles.push(scope.spawn(move || {
                let mut local = Vec::with_capacity(chunk.len());
                for dir in chunk {
                    let ws_match = find_matching_workspace(workspaces, dir);
                    if let Ok(project) = inspect_project_dir(
                        dir,
                        ws_match,
                        transfers,
                        current_os,
                        extra_excludes,
                    ) {
                        local.push(project);
                    }
                }
                local
            }));
        }
        for handle in handles {
            if let Ok(batch) = handle.join() {
                inspected.extend(batch);
            }
        }
    });

    let mut by_id: BTreeMap<String, DiscoveredProject> = BTreeMap::new();
    for project in inspected {
        let is_explicit_ws = config.workspaces.iter().any(|w| {
            w.project_id.as_deref() == Some(project.project_id.as_str())
                && if cfg!(target_os = "windows") {
                    normalize_existing_dir(&w.local_path)
                        .to_string_lossy()
                        .eq_ignore_ascii_case(&project.local_path.to_string_lossy())
                } else {
                    normalize_existing_dir(&w.local_path) == project.local_path
                }
        });
        match by_id.get(&project.project_id) {
            None => {
                by_id.insert(project.project_id.clone(), project);
            }
            Some(_) if is_explicit_ws => {
                by_id.insert(project.project_id.clone(), project);
            }
            Some(_) => {}
        }
    }

    let mut result: Vec<DiscoveredProject> = by_id.into_values().collect();
    result.sort_by(|a, b| {
        b.has_local_changes
            .cmp(&a.has_local_changes)
            .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
    });
    Ok(result)
}

/// Inspect a single local project directory, deriving its stable `project_id`, Git metadata,
/// estimated clean source size, and whether it has local changes since the last bundle for `current_os`.
pub fn inspect_project_dir(
    dir: &Path,
    workspace_mapping: Option<&WorkspaceMapping>,
    transfers: Option<&TransfersManifest>,
    current_os: &str,
    extra_excludes: &[String],
) -> Result<DiscoveredProject> {
    if !dir.is_dir() {
        return Err(AgySyncError::Config(format!(
            "Project directory does not exist: {}",
            dir.display()
        )));
    }

    let git_dir = dir.join(".git");
    let is_git_repo = git_dir.exists();
    let git_remote = if is_git_repo {
        git_stdout(dir, &["remote", "get-url", "origin"])
    } else {
        None
    };
    let git_head_sha = if is_git_repo {
        git_stdout(dir, &["rev-parse", "HEAD"])
    } else {
        None
    };

    let project_id = compute_stable_project_id(
        dir,
        workspace_mapping.and_then(|w| w.project_id.as_deref()),
    );

    let name = workspace_mapping
        .map(|w| w.alias.clone())
        .filter(|a| !a.trim().is_empty())
        .or_else(|| {
            dir.file_name()
                .map(|n| n.to_string_lossy().to_string())
        })
        .unwrap_or_else(|| project_id.clone());

    let (estimated_source_bytes, latest_mtime_unix_secs) =
        scan_project_metrics(dir, extra_excludes);

    let latest_any_bundle = transfers.and_then(|t| {
        t.bundles
            .values()
            .filter(|b| b.project_id == project_id)
            .max_by_key(|b| b.created_at)
    });
    let same_os_bundle = transfers.and_then(|t| {
        let key = crate::models::BundleRecord::retention_key(&project_id, current_os);
        t.bundles.get(&key)
    });
    let synced_at_ref = workspace_mapping.and_then(|w| w.last_synced_at_unix_secs);

    let reference_ts = [
        same_os_bundle.map(|b| b.created_at.timestamp()),
        latest_any_bundle.map(|b| b.created_at.timestamp()),
        synced_at_ref,
    ]
    .into_iter()
    .flatten()
    .max();

    let has_local_changes = match reference_ts {
        None => true,
        Some(ref_ts) => latest_mtime_unix_secs > ref_ts,
    };

    Ok(DiscoveredProject {
        project_id,
        name,
        local_path: dir.to_path_buf(),
        is_git_repo,
        git_remote,
        git_head_sha,
        has_local_changes,
        latest_mtime_unix_secs,
        estimated_source_bytes,
        alias: workspace_mapping.map(|w| w.alias.clone()),
        synced_bundle_sha256: workspace_mapping.and_then(|w| w.last_synced_sha256.clone()),
    })
}

/// Derive a deterministic `project_id`:
/// 1. If the directory is a Git repo with a root commit and/or normalized remote, hash
///    `"{root_commit}|{normalized_remote}"` into `proj_<12hex>` (identical across Windows/Linux/macOS!).
/// 2. Otherwise reuse any persisted `existing_id` from `config.toml`.
/// 3. Otherwise deterministically hash `"dir|{folder_name_lowercase}"` so non-Git projects always
///    resolve to the exact same `proj_<12hex>` across restarts and across Windows/Linux/macOS.
pub fn compute_stable_project_id(dir: &Path, existing_id: Option<&str>) -> String {
    if dir.join(".git").exists() {
        let root_commit = git_stdout(dir, &["rev-list", "--max-parents=0", "HEAD"])
            .and_then(|s| s.lines().next().map(|l| l.trim().to_string()))
            .filter(|s| !s.is_empty());
        let remote = git_stdout(dir, &["remote", "get-url", "origin"])
            .map(|r| normalize_git_remote(&r))
            .filter(|s| !s.is_empty());

        if root_commit.is_some() || remote.is_some() {
            let seed = format!(
                "{}|{}",
                root_commit.unwrap_or_default(),
                remote.unwrap_or_default()
            );
            let digest = sha256_bytes(seed.as_bytes());
            return format!("proj_{}", &digest[..12]);
        }
    }

    if let Some(id) = existing_id {
        let trimmed = id.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }

    if let Some(folder) = dir
        .file_name()
        .map(|n| n.to_string_lossy().trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
    {
        let digest = sha256_bytes(format!("dir|{folder}").as_bytes());
        return format!("proj_{}", &digest[..12]);
    }

    let raw = Uuid::new_v4().simple().to_string();
    format!("proj_{}", &raw[..12])
}

/// Normalize Git remote URLs (`git@github.com:user/repo.git` and `https://github.com/user/repo`)
/// into a canonical lowercase form so Windows/Linux/macOS derive the exact same `project_id`.
pub fn normalize_git_remote(url: &str) -> String {
    let trimmed = url.trim().trim_end_matches('/').trim_end_matches(".git");
    if let Some(rest) = trimmed.strip_prefix("git@") {
        // git@github.com:owner/repo -> github.com/owner/repo
        return rest.replacen(':', "/", 1).to_ascii_lowercase();
    }
    for scheme in ["https://", "http://", "ssh://git@", "ssh://"] {
        if let Some(rest) = trimmed.strip_prefix(scheme) {
            return rest.to_ascii_lowercase();
        }
    }
    trimmed.to_ascii_lowercase()
}

fn scan_project_metrics(dir: &Path, extra_excludes: &[String]) -> (u64, i64) {
    let extra_set: BTreeSet<String> = extra_excludes
        .iter()
        .map(|s| s.trim_matches(['/', '\\']).to_ascii_lowercase())
        .collect();

    let walker = WalkBuilder::new(dir)
        .hidden(false)
        .git_ignore(false)
        .git_global(false)
        .git_exclude(false)
        .filter_entry(move |entry| {
            if entry.depth() == 0 {
                return true;
            }
            if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                let name = entry.file_name().to_string_lossy();
                if DEFAULT_EXCLUDED_PROJECT_DIRS
                    .iter()
                    .any(|ex| ex.eq_ignore_ascii_case(&name))
                {
                    return false;
                }
                if extra_set.contains(&name.to_ascii_lowercase()) {
                    return false;
                }
            }
            true
        })
        .build();

    let mut total_bytes = 0u64;
    let mut latest_mtime = 0i64;

    for entry in walker.flatten() {
        if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
            continue;
        }
        if let Ok(meta) = entry.metadata() {
            total_bytes = total_bytes.saturating_add(meta.len());
            if let Ok(modified) = meta.modified() {
                if let Ok(dur) = modified.duration_since(UNIX_EPOCH) {
                    latest_mtime = latest_mtime.max(dur.as_secs() as i64);
                }
            }
        }
    }

    (total_bytes, latest_mtime)
}

fn extract_paths_from_summaries_db(db_path: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(conn) = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) else {
        return out;
    };
    let _ = conn.busy_timeout(Duration::from_secs(2));
    let Ok(mut stmt) =
        conn.prepare("SELECT DISTINCT workspace_uris FROM conversation_summaries WHERE workspace_uris != ''")
    else {
        return out;
    };
    let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) else {
        return out;
    };
    for raw in rows.flatten() {
        for uri in extract_file_uris(&raw) {
            if let Some(p) = file_uri_to_local_path(&uri) {
                out.push(p);
            }
        }
    }
    out
}

fn extract_project_roots_from_memory(root: &Path, effective: &AppPaths) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let is_brain = root.file_name().map(|n| n == "brain").unwrap_or(false);
    let mut walker = WalkDir::new(root).follow_links(false);
    if is_brain {
        walker = walker.max_depth(2);
    }

    for entry in walker.into_iter().filter_entry(|e| {
        if e.depth() == 0 {
            return true;
        }
        if e.file_type().is_dir() {
            let name = e.file_name().to_string_lossy();
            return !matches!(
                name.as_ref(),
                ".system_generated" | "scratch" | ".tempmediaStorage" | "browser_sandbox"
            );
        }
        true
    }) {
        let Ok(entry) = entry else { continue };
        if !entry.file_type().is_file() {
            continue;
        }
        let ext = entry
            .path()
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase());
        if !matches!(ext.as_deref(), Some("md" | "json" | "jsonl" | "txt" | "yaml" | "yml")) {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        if meta.len() > 2 * 1024 * 1024 {
            continue;
        }
        let Ok(text) = fs::read_to_string(entry.path()) else {
            continue;
        };
        for uri in extract_file_uris(&text) {
            if let Some(local) = file_uri_to_local_path(&uri) {
                if let Some(project_root) = climb_to_project_root(&local, effective) {
                    found.push(project_root);
                }
            }
        }
    }
    found
}

fn extract_file_uris(text: &str) -> Vec<String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r#"file:///[^\s"'`)\]>#,;]+"#).expect("valid file URI regex")
    });
    re.find_iter(text).map(|m| m.as_str().to_string()).collect()
}

pub(crate) fn file_uri_to_local_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file:///")?;
    let decoded = percent_decode_basic(rest);
    if cfg!(target_os = "windows") {
        // file:///C:/Users/... or file:///c:/...
        let bytes = decoded.as_bytes();
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            return Some(PathBuf::from(decoded.replace('/', "\\")));
        }
        None
    } else {
        Some(PathBuf::from(format!("/{}", decoded.trim_start_matches('/'))))
    }
}

fn percent_decode_basic(input: &str) -> String {
    let mut out = Vec::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Given a file or directory path referenced in memory, climb upward to find its `.git` root
/// (or project manifest root like `Cargo.toml` / `package.json`).
fn climb_to_project_root(path: &Path, effective: &AppPaths) -> Option<PathBuf> {
    let mut cur = if path.is_file() {
        path.parent()?.to_path_buf()
    } else if path.is_dir() {
        path.to_path_buf()
    } else {
        return None;
    };

    for _ in 0..8 {
        if !is_reasonable_project_dir(&cur, effective) {
            return None;
        }
        if cur.join(".git").exists() {
            return Some(cur);
        }
        let Some(parent) = cur.parent() else { break };
        if parent == cur {
            break;
        }
        cur = parent.to_path_buf();
    }
    None
}

pub(crate) fn is_reasonable_project_dir(dir: &Path, effective: &AppPaths) -> bool {
    if dir == effective.home_dir
        || dir.starts_with(&effective.gemini_dir)
        || dir.starts_with(&effective.agysync_dir)
        || dir.starts_with(&effective.opencode_config_dir)
        || dir.starts_with(&effective.opencode_data_dir)
    {
        return false;
    }
    // Never treat filesystem root (e.g. `C:\` or `/`) as a project.
    if dir.parent().is_none() {
        return false;
    }

    // Never treat OS / system / temporary directories as user projects (e.g. C:\Windows\System32).
    let norm = dir
        .to_string_lossy()
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_ascii_lowercase();

    // Strip optional Windows drive prefix ("c:/windows/system32" -> "/windows/system32")
    let path_without_drive = if norm.len() >= 2 && norm.as_bytes()[1] == b':' {
        &norm[2..]
    } else {
        norm.as_str()
    };

    const BLOCKED_ROOT_PREFIXES: &[&str] = &[
        "/windows",
        "/program files",
        "/program files (x86)",
        "/programdata",
        "/$recycle.bin",
        "/system volume information",
        "/recovery",
        "/perflogs",
        "/system",
        "/library",
        "/applications",
        "/private",
        "/cores",
        "/bin",
        "/sbin",
        "/usr",
        "/etc",
        "/var",
        "/lib",
        "/lib64",
        "/proc",
        "/sys",
        "/dev",
        "/boot",
        "/opt",
        "/run",
        "/tmp",
        "/root",
        "/snap",
    ];

    for prefix in BLOCKED_ROOT_PREFIXES {
        if path_without_drive == *prefix
            || path_without_drive.starts_with(&format!("{prefix}/"))
        {
            return false;
        }
    }

    let home_norm = effective
        .home_dir
        .to_string_lossy()
        .replace('\\', "/")
        .to_ascii_lowercase();
    let check_temp_block = !home_norm.contains("/appdata/local/temp");

    // Also block user AppData/Temp/Library cache paths
    !((check_temp_block && norm.contains("/appdata/local/temp"))
        || norm.contains("/appdata/roaming/microsoft")
        || norm.ends_with("/appdata")
        || norm.ends_with("/appdata/local")
        || norm.ends_with("/appdata/roaming")
        || norm.ends_with("/library")
        || norm.contains("/library/caches"))
}

pub(crate) fn looks_like_project_root(dir: &Path) -> bool {
    const MARKERS: &[&str] = &[
        ".git",
        "Cargo.toml",
        "package.json",
        "pyproject.toml",
        "requirements.txt",
        "go.mod",
        "pom.xml",
        "build.gradle",
        "build.gradle.kts",
        "composer.json",
        "Gemfile",
        "CMakeLists.txt",
        "Makefile",
        "README.md",
    ];
    if MARKERS.iter().any(|m| dir.join(m).exists()) {
        return true;
    }
    // Also detect .NET / IDE projects (*.sln, *.csproj, *.xcodeproj)
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten().take(40) {
            let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
            if name.ends_with(".sln")
                || name.ends_with(".csproj")
                || name.ends_with(".xcodeproj")
            {
                return true;
            }
        }
    }
    false
}

pub(crate) fn normalize_existing_dir(p: &Path) -> PathBuf {
    fs::canonicalize(p)
        .map(strip_windows_verbatim_prefix)
        .unwrap_or_else(|_| p.to_path_buf())
}

fn strip_windows_verbatim_prefix(p: PathBuf) -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        let s = p.to_string_lossy();
        if let Some(stripped) = s.strip_prefix(r"\\?\") {
            return PathBuf::from(stripped);
        }
    }
    p
}

fn find_matching_workspace<'a>(
    workspaces: &'a [WorkspaceMapping],
    dir: &Path,
) -> Option<&'a WorkspaceMapping> {
    let norm = normalize_existing_dir(dir);
    workspaces.iter().find(|w| {
        if cfg!(target_os = "windows") {
            normalize_existing_dir(&w.local_path)
                .to_string_lossy()
                .eq_ignore_ascii_case(&norm.to_string_lossy())
        } else {
            normalize_existing_dir(&w.local_path) == norm
        }
    })
}

fn git_stdout(dir: &Path, args: &[&str]) -> Option<String> {
    let mut cmd = Command::new("git");
    cmd.current_dir(dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0");
    #[cfg(target_os = "windows")]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let out = cmd.output().ok()?;
    if out.status.success() {
        let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !s.is_empty() {
            return Some(s);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::atomic_write_str;
    use tempfile::TempDir;

    fn run_git(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .current_dir(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn stable_project_id_matches_across_clones_and_non_git_persists() {
        let tmp = TempDir::new().unwrap();
        let repo_a = tmp.path().join("repo_a");
        let repo_b = tmp.path().join("repo_b");
        fs::create_dir_all(&repo_a).unwrap();

        run_git(&repo_a, &["init", "-b", "main"]);
        run_git(&repo_a, &["config", "user.name", "tester"]);
        run_git(&repo_a, &["config", "user.email", "tester@example.com"]);
        atomic_write_str(&repo_a.join("README.md"), "hello\n").unwrap();
        run_git(&repo_a, &["add", "."]);
        run_git(&repo_a, &["commit", "-m", "root commit"]);
        run_git(
            &repo_a,
            &["remote", "add", "origin", "https://github.com/User/Demo.git"],
        );

        // Clone repo_a into repo_b with SSH-style remote URL -> MUST yield identical project_id!
        run_git(tmp.path(), &["clone", repo_a.to_str().unwrap(), repo_b.to_str().unwrap()]);
        run_git(
            &repo_b,
            &["remote", "set-url", "origin", "git@github.com:user/demo.git"],
        );

        let id_a = compute_stable_project_id(&repo_a, None);
        let id_b = compute_stable_project_id(&repo_b, None);
        assert!(id_a.starts_with("proj_"));
        assert_eq!(id_a, id_b);

        // Non-git folder preserves existing id if provided, otherwise derives a deterministic proj_*
        let plain = tmp.path().join("plain_dir");
        fs::create_dir_all(&plain).unwrap();
        assert_eq!(
            compute_stable_project_id(&plain, Some("proj_custom123456")),
            "proj_custom123456"
        );
        let generated_1 = compute_stable_project_id(&plain, None);
        let generated_2 = compute_stable_project_id(&plain, None);
        assert!(generated_1.starts_with("proj_"));
        assert_eq!(generated_1, generated_2, "non-git project_id must be deterministic");
    }

    #[test]
    fn discovers_projects_from_workspaces_and_memory_and_excludes_build_dirs() {
        let tmp = TempDir::new().unwrap();
        let paths = AppPaths::from_roots(
            tmp.path().join("home"),
            tmp.path().join("home/.gemini"),
            tmp.path().join("home/.agysync"),
        );

        let proj = tmp.path().join("my_app");
        fs::create_dir_all(proj.join("node_modules/bigpkg")).unwrap();
        atomic_write_str(&proj.join("src/main.rs"), "fn main() {}\n").unwrap();
        atomic_write_str(&proj.join("node_modules/bigpkg/blob.js"), &"x".repeat(50_000)).unwrap();

        let mut cfg = SyncConfig::default();
        cfg.workspaces.push(WorkspaceMapping {
            alias: "my-app".to_string(),
            local_path: proj.clone(),
            project_id: Some("proj_fixed000001".to_string()),
            last_synced_sha256: None,
            last_synced_at_unix_secs: None,
        });

        let found = discover_projects(&paths, &cfg, None, &ProjectDiscoveryOptions::default()).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].project_id, "proj_fixed000001");
        assert!(found[0].estimated_source_bytes < 1000, "node_modules must be excluded from size");
        assert!(found[0].has_local_changes);
    }

    #[test]
    fn rejects_os_system_directories_like_system32() {
        let tmp = TempDir::new().unwrap();
        let paths = AppPaths::from_roots(
            tmp.path().join("home"),
            tmp.path().join("home/.gemini"),
            tmp.path().join("home/.agysync"),
        );

        assert!(!is_reasonable_project_dir(Path::new(r"C:\Windows\System32"), &paths));
        assert!(!is_reasonable_project_dir(Path::new(r"C:\Windows"), &paths));
        assert!(!is_reasonable_project_dir(Path::new(r"C:\Program Files\Git"), &paths));
        assert!(!is_reasonable_project_dir(Path::new("/usr/bin"), &paths));
        assert!(!is_reasonable_project_dir(Path::new("/etc"), &paths));
        assert!(!is_reasonable_project_dir(Path::new("/System/Library"), &paths));
        assert!(is_reasonable_project_dir(Path::new(r"D:\PROJECTS\MyApp"), &paths));
        assert!(is_reasonable_project_dir(Path::new("/home/user/projects/app"), &paths));
    }

    #[test]
    fn uploaded_dirty_git_repo_reports_up_to_date_until_files_change() {
        let tmp = TempDir::new().unwrap();
        let proj = tmp.path().join("dirty_repo");
        fs::create_dir_all(&proj).unwrap();
        run_git(&proj, &["init", "-b", "main"]);
        run_git(&proj, &["config", "user.name", "tester"]);
        run_git(&proj, &["config", "user.email", "tester@example.com"]);
        atomic_write_str(&proj.join("README.md"), "initial\n").unwrap();
        run_git(&proj, &["add", "."]);
        run_git(&proj, &["commit", "-m", "init"]);
        // Uncommitted modification (git status --porcelain is non-empty)
        atomic_write_str(&proj.join("README.md"), "edited locally\n").unwrap();

        let id = compute_stable_project_id(&proj, None);
        let mut transfers = TransfersManifest::default();
        let key = crate::models::BundleRecord::retention_key(&id, "windows");
        transfers.bundles.insert(
            key,
            crate::models::BundleRecord {
                project_id: id.clone(),
                project_name: "dirty_repo".to_string(),
                git_remote: None,
                source_os: "windows".to_string(),
                machine_name: "TEST-PC".to_string(),
                machine_id: Some("mach_test0000000001".to_string()),
                created_at: chrono::Utc::now() + chrono::Duration::seconds(5),
                provider: crate::models::BundleProviderKind::GithubRelease,
                is_public_link: false,
                total_size_bytes: 128,
                archive_sha256: "abc".to_string(),
                github: None,
                gofile: None,
                parts: Vec::new(),
            },
        );

        let inspected = inspect_project_dir(&proj, None, Some(&transfers), "windows", &[]).unwrap();
        assert!(
            !inspected.has_local_changes,
            "freshly uploaded working tree must report up-to-date even with uncommitted git edits"
        );
    }
}
