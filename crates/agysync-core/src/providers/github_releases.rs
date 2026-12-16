use crate::auth::{GITHUB_API_BASE, USER_AGENT};
use crate::bundler::ChunkArtifact;
use crate::error::{AgySyncError, Result};
use crate::manifest::sha256_file;
use crate::models::{BundlePart, GithubBundleRef};
use reqwest::blocking::{Body, Client};
use reqwest::StatusCode;
use serde::Deserialize;
use std::fs::{self, File};
use std::io::{self, BufWriter};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

pub const GITHUB_UPLOADS_BASE: &str = "https://uploads.github.com";

#[derive(Debug, Clone)]
pub struct GitHubReleasesClient {
    http: Client,
    api_base: String,
    upload_base: String,
}

#[derive(Debug, Clone)]
pub struct CreatedRelease {
    pub release_id: u64,
    pub release_tag: String,
    pub upload_base_url: String,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ResolvedGitHubLink {
    pub url: String,
    pub is_pages: bool,
    pub is_private: bool,
}

impl GitHubReleasesClient {
    pub fn new() -> Result<Self> {
        Self::with_endpoints(GITHUB_API_BASE, GITHUB_UPLOADS_BASE)
    }

    pub fn with_endpoints(
        api_base: impl Into<String>,
        upload_base: impl Into<String>,
    ) -> Result<Self> {
        let http = Client::builder()
            .user_agent(USER_AGENT)
            .timeout(Duration::from_secs(600))
            .build()
            .map_err(|e| AgySyncError::Transfer(format!("Failed to build HTTP client: {e}")))?;
        Ok(Self {
            http,
            api_base: api_base.into().trim_end_matches('/').to_string(),
            upload_base: upload_base.into().trim_end_matches('/').to_string(),
        })
    }

    /// Create a new Release in the private Vault repository for a project bundle upload.
    pub fn create_release(
        &self,
        owner: &str,
        repo: &str,
        tag: &str,
        title: &str,
        body_text: &str,
        token: &str,
    ) -> Result<CreatedRelease> {
        let url = format!("{}/repos/{owner}/{repo}/releases", self.api_base);
        let resp = self
            .http
            .post(&url)
            .bearer_auth(token)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .json(&serde_json::json!({
                "tag_name": tag,
                "name": title,
                "body": body_text,
                "draft": false,
                "prerelease": false
            }))
            .send()
            .map_err(|e| AgySyncError::Transfer(format!("GitHub create release failed: {e}")))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let err_body = resp.text().unwrap_or_default();
            return Err(AgySyncError::Transfer(format!(
                "GitHub create release returned HTTP {status}: {err_body}"
            )));
        }

        #[derive(Deserialize)]
        struct RespDto {
            id: u64,
            tag_name: String,
            upload_url: Option<String>,
        }

        let dto: RespDto = resp
            .json()
            .map_err(|e| AgySyncError::Transfer(format!("Invalid GitHub release JSON: {e}")))?;

        let upload_base_url = dto
            .upload_url
            .map(|u| u.split('{').next().unwrap_or(&u).to_string())
            .unwrap_or_else(|| {
                format!(
                    "{}/repos/{owner}/{repo}/releases/{}/assets",
                    self.upload_base, dto.id
                )
            });

        Ok(CreatedRelease {
            release_id: dto.id,
            release_tag: dto.tag_name,
            upload_base_url,
        })
    }

    /// Upload 1..N chunk files in parallel (bounded concurrency) using streaming file bodies
    /// with exponential backoff retries and size verification.
    pub fn upload_parts_parallel<F>(
        &self,
        release: &CreatedRelease,
        parts: &[ChunkArtifact],
        token: &str,
        max_concurrency: usize,
        on_bytes_uploaded: F,
    ) -> Result<Vec<BundlePart>>
    where
        F: Fn(u64, usize) + Send + Sync,
    {
        let concurrency = max_concurrency.clamp(1, 4);
        let uploaded_bytes = Arc::new(AtomicU64::new(0));
        let uploaded_parts_count = Arc::new(AtomicU64::new(0));
        let mut results: Vec<Option<BundlePart>> = vec![None; parts.len()];

        for batch_start in (0..parts.len()).step_by(concurrency) {
            let batch_end = (batch_start + concurrency).min(parts.len());
            let batch = &parts[batch_start..batch_end];

            let batch_res: Vec<Result<BundlePart>> = thread::scope(|scope| {
                let mut handles = Vec::with_capacity(batch.len());
                for chunk in batch {
                    let client = self.clone();
                    let upload_base = release.upload_base_url.clone();
                    let tok = token.to_string();
                    let bytes_counter = Arc::clone(&uploaded_bytes);
                    let parts_counter = Arc::clone(&uploaded_parts_count);
                    let cb = &on_bytes_uploaded;

                    handles.push(scope.spawn(move || {
                        let part =
                            client.upload_single_part_with_retry(&upload_base, chunk, &tok)?;
                        let total_b = bytes_counter.fetch_add(part.size, Ordering::SeqCst) + part.size;
                        let total_p = parts_counter.fetch_add(1, Ordering::SeqCst) as usize + 1;
                        cb(total_b, total_p);
                        Ok(part)
                    }));
                }

                handles
                    .into_iter()
                    .map(|h| {
                        h.join().unwrap_or_else(|_| {
                            Err(AgySyncError::Transfer(
                                "Asset upload worker thread panicked".to_string(),
                            ))
                        })
                    })
                    .collect()
            });

            for (offset, res) in batch_res.into_iter().enumerate() {
                results[batch_start + offset] = Some(res?);
            }
        }

        let mut final_parts: Vec<BundlePart> = results.into_iter().flatten().collect();
        final_parts.sort_by_key(|p| p.index);
        Ok(final_parts)
    }

    fn upload_single_part_with_retry(
        &self,
        upload_base_url: &str,
        chunk: &ChunkArtifact,
        token: &str,
    ) -> Result<BundlePart> {
        let mut last_err = String::new();
        for attempt in 0..3u32 {
            if attempt > 0 {
                thread::sleep(Duration::from_millis(500 * (1u64 << attempt)));
            }
            match self.upload_single_part(upload_base_url, chunk, token) {
                Ok(part) => return Ok(part),
                Err(e) => last_err = e.to_string(),
            }
        }
        Err(AgySyncError::Transfer(format!(
            "Failed to upload {} after 3 attempts: {last_err}",
            chunk.filename
        )))
    }

    fn upload_single_part(
        &self,
        upload_base_url: &str,
        chunk: &ChunkArtifact,
        token: &str,
    ) -> Result<BundlePart> {
        let file = File::open(&chunk.path).map_err(|e| AgySyncError::io_path(&chunk.path, e))?;
        let sep = if upload_base_url.contains('?') { "&" } else { "?" };
        let url = format!("{upload_base_url}{sep}name={}", url_encode_component(&chunk.filename));

        let resp = self
            .http
            .post(&url)
            .bearer_auth(token)
            .header("Accept", "application/vnd.github+json")
            .header("Content-Type", "application/octet-stream")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .body(Body::sized(file, chunk.size))
            .send()
            .map_err(|e| AgySyncError::Transfer(format!("Upload request failed: {e}")))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().unwrap_or_default();
            return Err(AgySyncError::Transfer(format!(
                "Asset upload returned HTTP {status}: {body}"
            )));
        }

        #[derive(Deserialize)]
        struct AssetDto {
            id: u64,
            size: u64,
            browser_download_url: Option<String>,
        }

        let dto: AssetDto = resp
            .json()
            .map_err(|e| AgySyncError::Transfer(format!("Invalid uploaded asset JSON: {e}")))?;

        if dto.size != chunk.size {
            return Err(AgySyncError::Transfer(format!(
                "Uploaded asset size mismatch for {}: local {} != remote {}",
                chunk.filename, chunk.size, dto.size
            )));
        }

        Ok(BundlePart {
            index: chunk.index,
            filename: chunk.filename.clone(),
            asset_id: Some(dto.id),
            download_url: dto.browser_download_url,
            size: chunk.size,
            sha256: chunk.sha256.clone(),
        })
    }

    /// Download all bundle parts from a private GitHub Release with streaming disk writes,
    /// exponential retries, and per-part SHA-256 verification.
    pub fn download_bundle_parts<F>(
        &self,
        owner: &str,
        repo: &str,
        parts: &[BundlePart],
        dest_dir: &Path,
        token: &str,
        mut on_progress: F,
    ) -> Result<Vec<(PathBuf, Option<String>)>>
    where
        F: FnMut(u64, usize),
    {
        fs::create_dir_all(dest_dir).map_err(|e| AgySyncError::io_path(dest_dir, e))?;
        let mut sorted = parts.to_vec();
        sorted.sort_by_key(|p| p.index);

        let mut downloaded = Vec::with_capacity(sorted.len());
        let mut total_bytes = 0u64;

        for (i, part) in sorted.iter().enumerate() {
            let out_path = dest_dir.join(&part.filename);
            let url = match part.asset_id {
                Some(id) => format!("{}/repos/{owner}/{repo}/releases/assets/{id}", self.api_base),
                None => part.download_url.clone().ok_or_else(|| {
                    AgySyncError::Transfer(format!("Missing asset_id/download_url for {}", part.filename))
                })?,
            };

            let mut last_err = String::new();
            let mut ok = false;
            for attempt in 0..3u32 {
                if attempt > 0 {
                    thread::sleep(Duration::from_millis(500 * (1u64 << attempt)));
                }
                match self.download_single_asset(&url, &out_path, &part.sha256, token) {
                    Ok(()) => {
                        ok = true;
                        break;
                    }
                    Err(e) => last_err = e.to_string(),
                }
            }
            if !ok {
                return Err(AgySyncError::Transfer(format!(
                    "Failed to download {} after 3 attempts: {last_err}",
                    part.filename
                )));
            }

            total_bytes = total_bytes.saturating_add(part.size);
            on_progress(total_bytes, i + 1);
            downloaded.push((out_path, Some(part.sha256.clone())));
        }

        Ok(downloaded)
    }

    fn download_single_asset(
        &self,
        url: &str,
        out_path: &Path,
        expected_sha256: &str,
        token: &str,
    ) -> Result<()> {
        let mut resp = self
            .http
            .get(url)
            .bearer_auth(token)
            .header("Accept", "application/octet-stream")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .send()
            .map_err(|e| AgySyncError::Transfer(format!("Download request failed: {e}")))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().unwrap_or_default();
            return Err(AgySyncError::Transfer(format!(
                "Asset download returned HTTP {status}: {body}"
            )));
        }

        let tmp_path = out_path.with_extension("downloading");
        {
            let file =
                File::create(&tmp_path).map_err(|e| AgySyncError::io_path(&tmp_path, e))?;
            let mut writer = BufWriter::with_capacity(256 * 1024, file);
            io::copy(&mut resp, &mut writer)
                .map_err(|e| AgySyncError::Transfer(format!("Failed streaming download: {e}")))?;
        }

        let actual = sha256_file(&tmp_path)?;
        if !actual.eq_ignore_ascii_case(expected_sha256) {
            let _ = fs::remove_file(&tmp_path);
            return Err(AgySyncError::Transfer(format!(
                "Downloaded asset SHA-256 mismatch: expected {expected_sha256}, got {actual}"
            )));
        }

        if out_path.exists() {
            let _ = fs::remove_file(out_path);
        }
        fs::rename(&tmp_path, out_path).map_err(|e| AgySyncError::io_path(out_path, e))?;
        Ok(())
    }

    /// Delete a previous GitHub Release and its tag (called ONLY after the replacement release
    /// is verified and `transfers.json` push is confirmed).
    pub fn delete_release_and_tag(
        &self,
        owner: &str,
        repo: &str,
        gh_ref: &GithubBundleRef,
        token: &str,
    ) -> Result<()> {
        let rel_url = format!(
            "{}/repos/{owner}/{repo}/releases/{}",
            self.api_base, gh_ref.release_id
        );
        let resp = self
            .http
            .delete(&rel_url)
            .bearer_auth(token)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .send()
            .map_err(|e| AgySyncError::Transfer(format!("Failed to delete old release: {e}")))?;

        if !resp.status().is_success() && resp.status() != StatusCode::NOT_FOUND {
            let status = resp.status();
            let body = resp.text().unwrap_or_default();
            return Err(AgySyncError::Transfer(format!(
                "Delete release returned HTTP {status}: {body}"
            )));
        }

        // Best-effort tag ref cleanup
        let tag_url = format!(
            "{}/repos/{owner}/{repo}/git/refs/tags/{}",
            self.api_base,
            url_encode_component(&gh_ref.release_tag)
        );
        let _ = self
            .http
            .delete(&tag_url)
            .bearer_auth(token)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .send();

        Ok(())
    }

    /// Resolve the best web URL for a GitHub project:
    /// 1. Its public GitHub Pages URL when the repository is public and has Pages enabled.
    /// 2. Its GitHub repository URL otherwise (private repo, no Pages, or offline fallback).
    pub fn resolve_project_web_url(
        &self,
        owner: &str,
        repo: &str,
        token: Option<&str>,
    ) -> ResolvedGitHubLink {
        let fallback_repo_url = format!("https://github.com/{owner}/{repo}");
        let repo_api = format!("{}/repos/{owner}/{repo}", self.api_base);

        let mut req = self
            .http
            .get(&repo_api)
            .timeout(Duration::from_secs(6))
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28");
        if let Some(tok) = token.filter(|t| !t.trim().is_empty()) {
            req = req.bearer_auth(tok);
        }

        #[derive(Deserialize)]
        struct RepoInfo {
            #[serde(default)]
            private: bool,
            #[serde(default)]
            has_pages: bool,
            html_url: Option<String>,
        }

        let Ok(resp) = req.send() else {
            return ResolvedGitHubLink {
                url: fallback_repo_url,
                is_pages: false,
                is_private: false,
            };
        };
        if !resp.status().is_success() {
            return ResolvedGitHubLink {
                url: fallback_repo_url,
                is_pages: false,
                is_private: false,
            };
        }

        let Ok(info) = resp.json::<RepoInfo>() else {
            return ResolvedGitHubLink {
                url: fallback_repo_url,
                is_pages: false,
                is_private: false,
            };
        };
        let repo_url = info
            .html_url
            .filter(|u| !u.trim().is_empty())
            .unwrap_or(fallback_repo_url);

        if info.private || !info.has_pages {
            return ResolvedGitHubLink {
                url: repo_url,
                is_pages: false,
                is_private: info.private,
            };
        }

        let pages_api = format!("{}/repos/{owner}/{repo}/pages", self.api_base);
        let mut pages_req = self
            .http
            .get(&pages_api)
            .timeout(Duration::from_secs(6))
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28");
        if let Some(tok) = token.filter(|t| !t.trim().is_empty()) {
            pages_req = pages_req.bearer_auth(tok);
        }

        #[derive(Deserialize)]
        struct PagesInfo {
            html_url: Option<String>,
            public: Option<bool>,
        }

        if let Ok(pages_resp) = pages_req.send() {
            if pages_resp.status().is_success() {
                if let Ok(pages) = pages_resp.json::<PagesInfo>() {
                    if pages.public == Some(false) {
                        return ResolvedGitHubLink {
                            url: repo_url,
                            is_pages: false,
                            is_private: true,
                        };
                    }
                    if let Some(pages_url) = pages
                        .html_url
                        .map(|u| u.trim().to_string())
                        .filter(|u| !u.is_empty())
                    {
                        return ResolvedGitHubLink {
                            url: pages_url,
                            is_pages: true,
                            is_private: false,
                        };
                    }
                }
            }
        }

        // Standard GitHub Pages URL fallback when `has_pages == true` on a public repo.
        let owner_lower = owner.to_ascii_lowercase();
        let default_pages = if repo.eq_ignore_ascii_case(&format!("{owner_lower}.github.io")) {
            format!("https://{owner_lower}.github.io/")
        } else {
            format!("https://{owner_lower}.github.io/{repo}/")
        };
        ResolvedGitHubLink {
            url: default_pages,
            is_pages: true,
            is_private: false,
        }
    }
}

/// Returns true if `remote_url` points to a GitHub repository.
pub fn is_github_remote_url(remote_url: &str) -> bool {
    let lower = remote_url.trim().to_ascii_lowercase();
    lower.contains("github.com/") || lower.starts_with("git@github.com:")
}

/// Extract `(owner, repo)` from a GitHub HTTPS or SSH remote URL.
pub fn parse_github_owner_repo(remote_url: &str) -> Result<(String, String)> {
    let normalized = remote_url
        .trim()
        .replace('\\', "/")
        .trim_end_matches('/')
        .trim_end_matches(".git")
        .to_string();
    let trimmed = normalized.as_str();
    let path_part = if let Some(rest) = trimmed.strip_prefix("git@github.com:") {
        rest
    } else if let Some(idx) = trimmed.find("github.com/") {
        &trimmed[idx + "github.com/".len()..]
    } else {
        // Fallback for local/mock remotes formatted as `.../owner/repo`
        let parts: Vec<&str> = trimmed.rsplit('/').take(2).collect();
        if parts.len() == 2 && !parts[0].is_empty() && !parts[1].is_empty() {
            return Ok((parts[1].to_string(), parts[0].to_string()));
        }
        return Err(AgySyncError::Transfer(format!(
            "Could not extract GitHub owner/repo from remote URL: {remote_url}"
        )));
    };

    let mut segs = path_part.split('/');
    let owner = segs.next().unwrap_or("").trim();
    let repo = segs.next().unwrap_or("").trim();
    if owner.is_empty() || repo.is_empty() {
        return Err(AgySyncError::Transfer(format!(
            "Invalid GitHub remote URL: {remote_url}"
        )));
    }
    Ok((owner.to_string(), repo.to_string()))
}

fn url_encode_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}
