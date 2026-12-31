pub mod github_releases;
pub mod gofile;
pub mod transfers_manifest;

pub use github_releases::{
    is_github_remote_url, parse_github_owner_repo, CreatedRelease, GitHubReleasesClient,
    ResolvedGitHubLink,
};
pub use gofile::{watch_downloads_for_file, GofileClient, GofileDownloadOutcome};
pub use transfers_manifest::{
    archive_machine_in_manifest, commit_and_push_bundle_record,
    commit_and_push_bundle_records_batch, load_transfers_manifest, record_local_machine_presence,
    save_transfers_manifest,
};

use crate::bundler::{archive_project_streaming, ArchiveOptions};
use crate::config::{sanitize_slug, AppPaths};
use crate::error::{AgySyncError, Result};
use crate::models::{
    AppSessionKind, BundlePart, BundleProviderKind, BundleRecord, DiscoveredProject,
    GithubBundleRef, OsKind, SyncConfig, TransferConfig,
};
use crate::vault_sync::Clock;
use std::fs;
use std::path::{Path, PathBuf};
use tempfile::TempDir;

/// Mandatory transparent privacy warning shown before any free Gofile upload.
pub const GOFILE_PRIVACY_WARNING: &str =
    "Cualquier persona con el enlace puede descargar estos datos. Los archivos subidos a Gofile gratuito se almacenan en un enlace público (aunque no listado).";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderSelection {
    GithubSingle,
    GithubMultipart,
    RecommendGofile {
        reason: String,
        privacy_warning: String,
    },
    GofileApproved,
}

/// Determine storage provider according to the hybrid size thresholds:
/// - <= 2 GiB: GitHub Private Release (single asset)
/// - > 2 GiB and <= 10 GB: GitHub Private Release (partitioned at 1,900 MiB)
/// - > 10 GB: Recommend Gofile with mandatory privacy warning (or proceed if consent/auto granted)
pub fn select_provider_for_size(
    total_size_bytes: u64,
    preferred: Option<BundleProviderKind>,
    gofile_consent_granted: bool,
    cfg: &TransferConfig,
) -> ProviderSelection {
    if preferred == Some(BundleProviderKind::Gofile) {
        if gofile_consent_granted || cfg.auto_gofile_over_limit {
            return ProviderSelection::GofileApproved;
        }
        return ProviderSelection::RecommendGofile {
            reason: "Se ha seleccionado Gofile gratuito como proveedor.".to_string(),
            privacy_warning: GOFILE_PRIVACY_WARNING.to_string(),
        };
    }

    if total_size_bytes > cfg.github_max_total_bytes {
        if gofile_consent_granted || cfg.auto_gofile_over_limit {
            return ProviderSelection::GofileApproved;
        }
        return ProviderSelection::RecommendGofile {
            reason: format!(
                "El paquete comprimido supera el límite recomendado de GitHub ({:.2} GB > {:.2} GB).",
                total_size_bytes as f64 / 1_000_000_000.0,
                cfg.github_max_total_bytes as f64 / 1_000_000_000.0
            ),
            privacy_warning: GOFILE_PRIVACY_WARNING.to_string(),
        };
    }

    if total_size_bytes > cfg.github_single_limit_bytes {
        ProviderSelection::GithubMultipart
    } else {
        ProviderSelection::GithubSingle
    }
}

#[derive(Debug, Clone)]
pub enum PublishOutcome {
    Published {
        bundle: Box<BundleRecord>,
        replaced_previous_same_os: bool,
    },
    NeedsGofileConsent {
        total_size_bytes: u64,
        reason: String,
        privacy_warning: String,
    },
}

#[derive(Debug, Clone)]
pub enum BundleDownloadResult {
    ReadyParts(Vec<(PathBuf, Option<String>)>),
    NeedsBrowserFallback(GofileDownloadOutcome),
}

pub struct PublishRequest<'a> {
    pub project: &'a DiscoveredProject,
    pub os: OsKind,
    pub machine_name: String,
    pub machine_id: Option<String>,
    pub preferred_provider: Option<BundleProviderKind>,
    pub gofile_consent_granted: bool,
    pub github_token: Option<&'a str>,
    pub allow_local_only_vault: bool,
}

#[derive(Debug, Clone)]
pub enum StagedUpload {
    Ready(Box<BundleRecord>),
    NeedsGofileConsent {
        total_size_bytes: u64,
        reason: String,
        privacy_warning: String,
    },
}

/// Phase 1+2 of bundle publication: compress in streaming (`tar` + `zstdmt`), upload parts
/// to GitHub Private Releases or Gofile, and verify sizes + SHA-256.
/// Does NOT touch `transfers.json` or delete any previous release — safe to run in parallel
/// across multiple projects before committing a single batched `transfers.json` push!
#[allow(clippy::too_many_arguments)]
pub fn upload_project_bundle_stage<F>(
    paths: &AppPaths,
    config: &SyncConfig,
    req: &PublishRequest<'_>,
    gh_client: &GitHubReleasesClient,
    gofile_client: &GofileClient,
    clock: &dyn Clock,
    mut on_progress: F,
) -> Result<StagedUpload>
where
    F: FnMut(&str, u64, u64, usize, usize) + Send,
{
    let effective = paths.with_config_overrides(config);
    fs::create_dir_all(effective.staging_dir())
        .map_err(|e| AgySyncError::io_path(effective.staging_dir(), e))?;
    let work_tmp = TempDir::new_in(effective.staging_dir())?;

    // If Gofile was explicitly chosen and approved, keep a single unsplit archive stream.
    let chunk_limit = if req.preferred_provider == Some(BundleProviderKind::Gofile)
        && (req.gofile_consent_granted || config.transfers.auto_gofile_over_limit)
    {
        u64::MAX
    } else {
        config.transfers.chunk_size_bytes
    };

    let archive_opts = ArchiveOptions {
        chunk_size_bytes: chunk_limit,
        extra_excludes: config.transfers.extra_bundle_excludes.clone(),
        ..Default::default()
    };

    on_progress("compressing", 0, req.project.estimated_source_bytes, 0, 0);
    let archive = archive_project_streaming(
        &req.project.local_path,
        work_tmp.path(),
        &req.project.name,
        &archive_opts,
        |bytes| on_progress("compressing", bytes, req.project.estimated_source_bytes, 0, 0),
    )?;

    let selection = select_provider_for_size(
        archive.total_size_bytes,
        req.preferred_provider,
        req.gofile_consent_granted,
        &config.transfers,
    );

    if let ProviderSelection::RecommendGofile {
        reason,
        privacy_warning,
    } = selection
    {
        return Ok(StagedUpload::NeedsGofileConsent {
            total_size_bytes: archive.total_size_bytes,
            reason,
            privacy_warning,
        });
    }

    let now = clock.now();
    let total_parts = archive.parts.len();
    on_progress("uploading", 0, archive.total_size_bytes, 0, total_parts);

    let (provider_kind, is_public_link, github_ref, gofile_ref, uploaded_parts) = match selection {
        ProviderSelection::GithubSingle | ProviderSelection::GithubMultipart => {
            let token = req.github_token.ok_or_else(|| {
                AgySyncError::Auth(
                    "GitHub token required to upload project bundles to Private Releases".to_string(),
                )
            })?;
            let remote_url = config.git.remote_url.as_deref().ok_or_else(|| {
                AgySyncError::Transfer("Vault Git remote_url is not configured".to_string())
            })?;
            let (owner, repo) = parse_github_owner_repo(remote_url)?;
            // Fast-path: only bootstrap the Vault repo when local HEAD doesn't exist yet,
            // avoiding an extra network `git fetch` on every upload. If GitHub still returns
            // HTTP 422 ("Repository is empty."), bootstrap once and retry `create_release`.
            if !crate::git_engine::GitEngine::new(&effective.vault_dir).has_head_commit() {
                let _ = crate::auth::ensure_vault_not_empty(
                    &effective,
                    config,
                    Some(token),
                    req.allow_local_only_vault,
                );
            }
            let tag = format!(
                "{}-{}-{}-{}",
                effective.session.release_prefix(),
                sanitize_slug(&req.project.project_id),
                req.os.as_str(),
                now.timestamp_millis()
            );
            let title = if effective.session == AppSessionKind::OpenCode {
                format!("[OpenSync] {} ({})", req.project.name, req.os.as_str())
            } else {
                format!("{} ({})", req.project.name, req.os.as_str())
            };
            let body = format!(
                "Project bundle `{}` from `{}` ({}) — {} bytes, {} part(s).",
                req.project.project_id,
                req.machine_name,
                req.os.as_str(),
                archive.total_size_bytes,
                total_parts
            );

            let created = match gh_client.create_release(&owner, &repo, &tag, &title, &body, token) {
                Ok(c) => c,
                Err(e) if e.to_string().contains("Repository is empty") => {
                    let _ = crate::auth::ensure_vault_not_empty(
                        &effective,
                        config,
                        Some(token),
                        req.allow_local_only_vault,
                    );
                    gh_client.create_release(&owner, &repo, &tag, &title, &body, token)?
                }
                Err(e) => return Err(e),
            };
            let upload_res = {
                let progress_cb = std::sync::Mutex::new(&mut on_progress);
                gh_client.upload_parts_parallel(
                    &created,
                    &archive.parts,
                    token,
                    3,
                    |bytes, count| {
                        if let Ok(mut cb) = progress_cb.lock() {
                            (*cb)(
                                "uploading",
                                bytes,
                                archive.total_size_bytes,
                                count,
                                total_parts,
                            );
                        }
                    },
                )
            };

            let parts = match upload_res {
                Ok(p) => p,
                Err(e) => {
                    // Roll back only the newly created partial release; previous release stays 100% safe!
                    let _ = gh_client.delete_release_and_tag(
                        &owner,
                        &repo,
                        &GithubBundleRef {
                            release_id: created.release_id,
                            release_tag: created.release_tag.clone(),
                        },
                        token,
                    );
                    return Err(e);
                }
            };

            on_progress(
                "verifying",
                archive.total_size_bytes,
                archive.total_size_bytes,
                parts.len(),
                total_parts,
            );

            (
                BundleProviderKind::GithubRelease,
                false,
                Some(GithubBundleRef {
                    release_id: created.release_id,
                    release_tag: created.release_tag,
                }),
                None,
                parts,
            )
        }
        ProviderSelection::GofileApproved => {
            let mut first_ref: Option<crate::models::GofileBundleRef> = None;
            let mut uploaded_refs: Vec<crate::models::GofileBundleRef> = Vec::new();
            let mut uploaded = Vec::with_capacity(archive.parts.len());

            for (idx, chunk) in archive.parts.iter().enumerate() {
                let (folder_opt, token_opt) = match &first_ref {
                    Some(r) => (Some(r.folder_id.as_str()), Some(r.guest_token.as_str())),
                    None => (None, None),
                };
                let uploaded_ref = match gofile_client.upload_file(&chunk.path, folder_opt, token_opt)
                {
                    Ok(r) => r,
                    Err(e) => {
                        for prev_ref in &uploaded_refs {
                            let _ = gofile_client.delete_previous_bundle(prev_ref);
                        }
                        return Err(e);
                    }
                };
                let download_page = uploaded_ref.download_page.clone();
                if first_ref.is_none() {
                    first_ref = Some(uploaded_ref.clone());
                }
                uploaded_refs.push(uploaded_ref);
                uploaded.push(BundlePart {
                    index: chunk.index,
                    filename: chunk.filename.clone(),
                    asset_id: None,
                    download_url: Some(download_page),
                    size: chunk.size,
                    sha256: chunk.sha256.clone(),
                });
                on_progress(
                    "uploading",
                    uploaded.iter().map(|p| p.size).sum(),
                    archive.total_size_bytes,
                    idx + 1,
                    total_parts,
                );
            }

            (
                BundleProviderKind::Gofile,
                true,
                None,
                first_ref,
                uploaded,
            )
        }
        ProviderSelection::RecommendGofile { .. } => unreachable!(),
    };

    let bundle = BundleRecord {
        project_id: req.project.project_id.clone(),
        project_name: req.project.name.clone(),
        git_remote: req.project.git_remote.clone(),
        source_os: req.os.as_str().to_string(),
        machine_name: req.machine_name.clone(),
        machine_id: req.machine_id.clone(),
        created_at: now,
        provider: provider_kind,
        is_public_link,
        total_size_bytes: archive.total_size_bytes,
        archive_sha256: archive.archive_sha256,
        github: github_ref,
        gofile: gofile_ref,
        parts: uploaded_parts,
    };

    Ok(StagedUpload::Ready(Box::new(bundle)))
}

/// Phase 4 of bundle publication: safely delete the replaced previous bundle of the SAME
/// `(project_id, source_os)`. Must ONLY be called after `transfers.json` push is confirmed.
pub fn cleanup_previous_same_os_bundle(
    config: &SyncConfig,
    prev: &BundleRecord,
    github_token: Option<&str>,
    gh_client: &GitHubReleasesClient,
    gofile_client: &GofileClient,
) -> bool {
    match prev.provider {
        BundleProviderKind::GithubRelease => {
            if let (Some(prev_gh), Some(token), Some(remote_url)) =
                (&prev.github, github_token, config.git.remote_url.as_deref())
            {
                if let Ok((owner, repo)) = parse_github_owner_repo(remote_url) {
                    return gh_client
                        .delete_release_and_tag(&owner, &repo, prev_gh, token)
                        .is_ok();
                }
            }
            false
        }
        BundleProviderKind::Gofile => {
            if let Some(prev_gf) = &prev.gofile {
                // Delete the whole folder when available so multipart Gofile uploads leave no orphaned parts.
                let target = if !prev_gf.folder_id.is_empty() {
                    crate::models::GofileBundleRef {
                        file_id: prev_gf.folder_id.clone(),
                        ..prev_gf.clone()
                    }
                } else {
                    prev_gf.clone()
                };
                return gofile_client.delete_previous_bundle(&target).is_ok();
            }
            false
        }
    }
}

/// End-to-end safe bundle publication implementing the mandatory 4-step per-OS retention sequence:
/// 1. Compress + chunk in streaming (`tar` + `zstdmt`)
/// 2. Upload all new files/parts under a new tag/folder & verify sizes + SHA-256
/// 3. Atomically update `vault/transfers.json` (`{project_id}:{source_os}`) and confirm `git push`
/// 4. ONLY after step 3 succeeds, delete the previous bundle for that SAME `(project_id, source_os)`
///    (never touching bundles from other OSes).
#[allow(clippy::too_many_arguments)]
pub fn publish_project_bundle<F>(
    paths: &AppPaths,
    config: &SyncConfig,
    req: &PublishRequest<'_>,
    gh_client: &GitHubReleasesClient,
    gofile_client: &GofileClient,
    clock: &dyn Clock,
    mut on_progress: F,
) -> Result<PublishOutcome>
where
    F: FnMut(&str, u64, u64, usize, usize) + Send,
{
    let bundle = match upload_project_bundle_stage(
        paths,
        config,
        req,
        gh_client,
        gofile_client,
        clock,
        &mut on_progress,
    )? {
        StagedUpload::Ready(b) => *b,
        StagedUpload::NeedsGofileConsent {
            total_size_bytes,
            reason,
            privacy_warning,
        } => {
            return Ok(PublishOutcome::NeedsGofileConsent {
                total_size_bytes,
                reason,
                privacy_warning,
            });
        }
    };

    // Step 3: Commit & push transfers.json BEFORE deleting any previous same-OS version!
    let previous_same_os = commit_and_push_bundle_record(
        paths,
        config,
        req.github_token,
        bundle.clone(),
        req.allow_local_only_vault,
    )?;

    // Step 4: Only NOW safely clean up the previous bundle of the SAME (project_id, source_os).
    let mut replaced_previous = false;
    if let Some(prev) = previous_same_os {
        debug_assert_eq!(prev.project_id, bundle.project_id);
        debug_assert_eq!(prev.source_os, bundle.source_os);
        on_progress(
            "cleaning_old",
            bundle.total_size_bytes,
            bundle.total_size_bytes,
            bundle.parts.len(),
            bundle.parts.len(),
        );
        replaced_previous = cleanup_previous_same_os_bundle(
            config,
            &prev,
            req.github_token,
            gh_client,
            gofile_client,
        );
    }

    Ok(PublishOutcome::Published {
        bundle: Box::new(bundle),
        replaced_previous_same_os: replaced_previous,
    })
}

/// Helper to return local download destination paths for a remote bundle.
pub fn download_bundle_to_dir(
    config: &SyncConfig,
    bundle: &BundleRecord,
    dest_dir: &Path,
    github_token: Option<&str>,
    gh_client: &GitHubReleasesClient,
    gofile_client: &GofileClient,
) -> Result<BundleDownloadResult> {
    match bundle.provider {
        BundleProviderKind::GithubRelease => {
            let token = github_token.ok_or_else(|| {
                AgySyncError::Auth(
                    "GitHub token required to download private release bundle".to_string(),
                )
            })?;
            let remote_url = config.git.remote_url.as_deref().ok_or_else(|| {
                AgySyncError::Transfer("Vault remote_url not configured".to_string())
            })?;
            let (owner, repo) = parse_github_owner_repo(remote_url)?;
            let parts = gh_client.download_bundle_parts(
                &owner,
                &repo,
                &bundle.parts,
                dest_dir,
                token,
                |_, _| {},
            )?;
            Ok(BundleDownloadResult::ReadyParts(parts))
        }
        BundleProviderKind::Gofile => {
            let gofile_ref = bundle.gofile.as_ref().ok_or_else(|| {
                AgySyncError::Transfer("Gofile bundle metadata is missing".to_string())
            })?;
            if bundle.parts.is_empty() {
                return Err(AgySyncError::Transfer(
                    "Gofile bundle has no parts".to_string(),
                ));
            }
            let mut sorted = bundle.parts.clone();
            sorted.sort_by_key(|p| p.index);
            let mut ready = Vec::with_capacity(sorted.len());
            for part in &sorted {
                match gofile_client.download_file_or_fallback(
                    gofile_ref,
                    &part.filename,
                    &part.sha256,
                    dest_dir,
                )? {
                    GofileDownloadOutcome::Downloaded(path) => {
                        ready.push((path, Some(part.sha256.clone())));
                    }
                    fallback @ GofileDownloadOutcome::ManualBrowserFallback { .. } => {
                        return Ok(BundleDownloadResult::NeedsBrowserFallback(fallback));
                    }
                }
            }
            Ok(BundleDownloadResult::ReadyParts(ready))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::atomic_write_str;
    use crate::projects::inspect_project_dir;
    use chrono::{DateTime, TimeZone, Utc};
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, AtomicU64};
    use std::sync::{Arc, Mutex};
    use tempfile::TempDir;

    struct SteppingClock(Mutex<DateTime<Utc>>);
    impl Clock for SteppingClock {
        fn now(&self) -> DateTime<Utc> {
            let mut g = self.0.lock().unwrap();
            let cur = *g;
            *g += chrono::Duration::seconds(60);
            cur
        }
    }

    struct MockReleaseServer {
        base_url: String,
        deleted_releases: Arc<Mutex<Vec<u64>>>,
        fail_uploads: Arc<AtomicBool>,
    }

    fn spawn_mock_release_and_gofile_server() -> MockReleaseServer {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");
        let base_for_thread = base_url.clone();

        let next_rel_id = Arc::new(AtomicU64::new(100));
        let next_asset_id = Arc::new(AtomicU64::new(500));
        let deleted_releases = Arc::new(Mutex::new(Vec::<u64>::new()));
        let fail_uploads = Arc::new(AtomicBool::new(false));

        let del_c = Arc::clone(&deleted_releases);
        let fail_c = Arc::clone(&fail_uploads);

        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut header_bytes = Vec::new();
                let mut byte = [0u8; 1];
                while stream.read_exact(&mut byte).is_ok() {
                    header_bytes.push(byte[0]);
                    if header_bytes.ends_with(b"\r\n\r\n") {
                        break;
                    }
                }
                let header_str = String::from_utf8_lossy(&header_bytes).to_string();
                let first_line = header_str.lines().next().unwrap_or("").to_string();
                let content_len: usize = header_str
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        if k.eq_ignore_ascii_case("content-length") {
                            v.trim().parse().ok()
                        } else {
                            None
                        }
                    })
                    .unwrap_or(0);

                let mut body_buf = vec![0u8; content_len];
                if content_len > 0 {
                    let _ = stream.read_exact(&mut body_buf);
                }

                let (status, resp_body) = if first_line.starts_with("POST /repos/")
                    && first_line.contains("/releases ")
                {
                    let id = next_rel_id.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let parsed: serde_json::Value =
                        serde_json::from_slice(&body_buf).unwrap_or_default();
                    let tag = parsed["tag_name"].as_str().unwrap_or("tag");
                    (
                        "201 Created",
                        serde_json::json!({
                            "id": id,
                            "tag_name": tag,
                            "upload_url": format!("{base_for_thread}/upload/releases/{id}/assets{{?name}}")
                        })
                        .to_string(),
                    )
                } else if first_line.starts_with("POST /upload/releases/") {
                    if fail_c.load(std::sync::atomic::Ordering::SeqCst) {
                        ("500 Internal Server Error", r#"{"message":"simulated upload failure"}"#.to_string())
                    } else {
                        let aid = next_asset_id.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        (
                            "201 Created",
                            serde_json::json!({
                                "id": aid,
                                "size": body_buf.len(),
                                "browser_download_url": format!("{base_for_thread}/dl/{aid}")
                            })
                            .to_string(),
                        )
                    }
                } else if first_line.starts_with("DELETE /repos/") && first_line.contains("/releases/") {
                    if let Some(seg) = first_line.split_whitespace().nth(1) {
                        if let Some(id_str) = seg.rsplit('/').next() {
                            if let Ok(id) = id_str.parse::<u64>() {
                                del_c.lock().unwrap().push(id);
                            }
                        }
                    }
                    ("204 No Content", String::new())
                } else if first_line.starts_with("DELETE /repos/") && first_line.contains("/git/refs/tags/") {
                    ("204 No Content", String::new())
                } else if first_line.starts_with("GET /servers ") {
                    ("200 OK", r#"{"status":"ok","data":{"servers":[{"name":"store1"}]}}"#.to_string())
                } else if first_line.starts_with("POST /gofile/upload") {
                    (
                        "200 OK",
                        r#"{"status":"ok","data":{"downloadPage":"https://gofile.io/d/TEST12","parentFolder":"fld_1","id":"fil_1","guestToken":"gt_secret"}}"#
                            .to_string(),
                    )
                } else if first_line.starts_with("DELETE /contents ") {
                    ("200 OK", r#"{"status":"ok"}"#.to_string())
                } else {
                    ("404 Not Found", r#"{"message":"not found"}"#.to_string())
                };

                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                    resp_body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });

        MockReleaseServer {
            base_url,
            deleted_releases,
            fail_uploads,
        }
    }

    #[test]
    fn per_os_retention_failure_safety_and_gofile_threshold_recommendation() {
        let tmp = TempDir::new().unwrap();
        let bare = tmp.path().join("vault_remote.git");
        assert!(std::process::Command::new("git")
            .args(["init", "--bare"])
            .arg(&bare)
            .output()
            .unwrap()
            .status
            .success());

        let server = spawn_mock_release_and_gofile_server();
        let gh = GitHubReleasesClient::with_endpoints(&server.base_url, &server.base_url).unwrap();
        let gf = GofileClient::with_endpoints(
            &server.base_url,
            Some(format!("{}/gofile/upload", server.base_url)),
        )
        .unwrap();

        let paths = AppPaths::from_roots(
            tmp.path().join("home"),
            tmp.path().join("home/.gemini"),
            tmp.path().join("home/.agysync"),
        );

        let proj_dir = tmp.path().join("my_project");
        atomic_write_str(&proj_dir.join("main.rs"), "fn main() { println!(\"v1\"); }\n").unwrap();
        let project = inspect_project_dir(&proj_dir, None, None, "windows", &[]).unwrap();

        let mut cfg = SyncConfig::default();
        // Use bare local remote URL formatted cleanly with owner/repo suffix via git config override
        let vault_git = crate::git_engine::GitEngine::new(&paths.vault_dir);
        vault_git
            .ensure_initialized("main", Some(&bare.to_string_lossy()))
            .unwrap();
        // Store a GitHub-style remote_url in config? Wait: GitEngine pushes to config.git.remote_url!
        // Our parse_github_owner_repo handles `.../owner/repo` fallback, so name bare dir `owner/repo.git`!
        let bare_named = tmp.path().join("owner").join("vault.git");
        fs::create_dir_all(bare_named.parent().unwrap()).unwrap();
        assert!(std::process::Command::new("git")
            .args(["init", "--bare"])
            .arg(&bare_named)
            .output()
            .unwrap()
            .status
            .success());
        cfg.git.remote_url = Some(bare_named.to_string_lossy().to_string());
        vault_git
            .set_remote_origin(&bare_named.to_string_lossy())
            .unwrap();

        let clock = SteppingClock(Mutex::new(Utc.with_ymd_and_hms(2026, 12, 16, 9, 0, 0).unwrap()));

        // 1. Upload v1 from Windows (release_id = 100)
        let out_win_1 = publish_project_bundle(
            &paths,
            &cfg,
            &PublishRequest {
                project: &project,
                os: OsKind::Windows,
                machine_name: "WIN-PC".to_string(),
                machine_id: Some("mach_winpc0000000001".to_string()),
                preferred_provider: None,
                gofile_consent_granted: false,
                github_token: Some("tok_test"),
                allow_local_only_vault: false,
            },
            &gh,
            &gf,
            &clock,
            |_, _, _, _, _| {},
        )
        .unwrap();
        let win1_id = match out_win_1 {
            PublishOutcome::Published { bundle, replaced_previous_same_os } => {
                assert!(!replaced_previous_same_os);
                bundle.github.unwrap().release_id
            }
            _ => panic!("expected Published"),
        };

        // 2. Upload v1 from Linux (release_id = 101) -> MUST NOT delete Windows release!
        let out_lin_1 = publish_project_bundle(
            &paths,
            &cfg,
            &PublishRequest {
                project: &project,
                os: OsKind::Linux,
                machine_name: "CACHY-BOX".to_string(),
                machine_id: Some("mach_linux0000000001".to_string()),
                preferred_provider: None,
                gofile_consent_granted: false,
                github_token: Some("tok_test"),
                allow_local_only_vault: false,
            },
            &gh,
            &gf,
            &clock,
            |_, _, _, _, _| {},
        )
        .unwrap();
        let lin1_id = match out_lin_1 {
            PublishOutcome::Published { bundle, replaced_previous_same_os } => {
                assert!(!replaced_previous_same_os);
                bundle.github.unwrap().release_id
            }
            _ => panic!("expected Published"),
        };
        assert!(server.deleted_releases.lock().unwrap().is_empty());

        // 3. Simulate failure mid-upload on Windows -> MUST NOT delete win1_id or lin1_id!
        server.fail_uploads.store(true, std::sync::atomic::Ordering::SeqCst);
        let err_res = publish_project_bundle(
            &paths,
            &cfg,
            &PublishRequest {
                project: &project,
                os: OsKind::Windows,
                machine_name: "WIN-PC".to_string(),
                machine_id: Some("mach_winpc0000000001".to_string()),
                preferred_provider: None,
                gofile_consent_granted: false,
                github_token: Some("tok_test"),
                allow_local_only_vault: false,
            },
            &gh,
            &gf,
            &clock,
            |_, _, _, _, _| {},
        );
        assert!(err_res.is_err());
        {
            let deleted = server.deleted_releases.lock().unwrap();
            assert!(!deleted.contains(&win1_id), "failed upload must never delete previous release!");
            assert!(!deleted.contains(&lin1_id));
        }

        // 4. Upload v2 from Windows successfully -> deletes win1_id ONLY, keeps lin1_id intact!
        server.fail_uploads.store(false, std::sync::atomic::Ordering::SeqCst);
        let out_win_2 = publish_project_bundle(
            &paths,
            &cfg,
            &PublishRequest {
                project: &project,
                os: OsKind::Windows,
                machine_name: "WIN-PC".to_string(),
                machine_id: Some("mach_winpc0000000001".to_string()),
                preferred_provider: None,
                gofile_consent_granted: false,
                github_token: Some("tok_test"),
                allow_local_only_vault: false,
            },
            &gh,
            &gf,
            &clock,
            |_, _, _, _, _| {},
        )
        .unwrap();
        assert!(matches!(
            out_win_2,
            PublishOutcome::Published {
                replaced_previous_same_os: true,
                ..
            }
        ));
        {
            let deleted = server.deleted_releases.lock().unwrap();
            assert!(deleted.contains(&win1_id), "old Windows release must be deleted after v2 push");
            assert!(!deleted.contains(&lin1_id), "Linux release MUST remain untouched!");
        }

        // Verify transfers.json still holds BOTH windows and linux entries!
        let manifest = load_transfers_manifest(&paths).unwrap();
        assert!(manifest
            .bundles
            .contains_key(&BundleRecord::retention_key(&project.project_id, "windows")));
        assert!(manifest
            .bundles
            .contains_key(&BundleRecord::retention_key(&project.project_id, "linux")));

        // 5. Threshold > 10 GB test -> recommends Gofile with mandatory privacy warning!
        let mut tiny_limit_cfg = cfg.clone();
        tiny_limit_cfg.transfers.github_max_total_bytes = 10; // simulate > 10 GB threshold
        let needs_consent = publish_project_bundle(
            &paths,
            &tiny_limit_cfg,
            &PublishRequest {
                project: &project,
                os: OsKind::MacOs,
                machine_name: "MACBOOK".to_string(),
                machine_id: Some("mach_macos0000000001".to_string()),
                preferred_provider: None,
                gofile_consent_granted: false,
                github_token: Some("tok_test"),
                allow_local_only_vault: false,
            },
            &gh,
            &gf,
            &clock,
            |_, _, _, _, _| {},
        )
        .unwrap();
        match needs_consent {
            PublishOutcome::NeedsGofileConsent { privacy_warning, .. } => {
                assert!(privacy_warning.contains("Cualquier persona con el enlace"));
            }
            _ => panic!("expected NeedsGofileConsent"),
        }

        // With explicit consent -> publishes to Gofile with is_public_link = true!
        let gf_pub = publish_project_bundle(
            &paths,
            &tiny_limit_cfg,
            &PublishRequest {
                project: &project,
                os: OsKind::MacOs,
                machine_name: "MACBOOK".to_string(),
                machine_id: Some("mach_macos0000000001".to_string()),
                preferred_provider: None,
                gofile_consent_granted: true,
                github_token: Some("tok_test"),
                allow_local_only_vault: false,
            },
            &gh,
            &gf,
            &clock,
            |_, _, _, _, _| {},
        )
        .unwrap();
        match gf_pub {
            PublishOutcome::Published { bundle, .. } => {
                assert_eq!(bundle.provider, BundleProviderKind::Gofile);
                assert!(bundle.is_public_link);
                assert_eq!(
                    bundle.gofile.as_ref().unwrap().download_page,
                    "https://gofile.io/d/TEST12"
                );
            }
            _ => panic!("expected Gofile Published"),
        }
    }
}
