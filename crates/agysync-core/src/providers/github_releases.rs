use crate::auth::{GITHUB_API_BASE, USER_AGENT};
use crate::bundler::ChunkArtifact;
use crate::config::{is_allowed_https_url, validate_single_filename};
use crate::error::{AgySyncError, Result};
use crate::manifest::sha256_file;
use crate::models::{BundlePart, GithubBundleRef};
use reqwest::blocking::{Body, Client};
use reqwest::{StatusCode, Url};
use serde::Deserialize;
use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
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
            .connect_timeout(Duration::from_secs(30))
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
        let url = format!(
            "{}/repos/{}/{}/releases",
            self.api_base,
            url_encode_component(owner),
            url_encode_component(repo)
        );
        let resp = self
            .http
            .post(&url)
            .timeout(Duration::from_secs(30))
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
                Err((retryable, msg)) => {
                    last_err = msg;
                    if !retryable {
                        break;
                    }
                }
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
    ) -> std::result::Result<BundlePart, (bool, String)> {
        let file = File::open(&chunk.path)
            .map_err(|e| (false, AgySyncError::io_path(&chunk.path, e).to_string()))?;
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
            .map_err(|e| (true, format!("Upload request failed: {e}")))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().unwrap_or_default();
            let retryable = status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS;
            return Err((retryable, format!("Asset upload returned HTTP {status}: {body}")));
        }

        #[derive(Deserialize)]
        struct AssetDto {
            id: u64,
            size: u64,
            browser_download_url: Option<String>,
        }

        let dto: AssetDto = resp
            .json()
            .map_err(|e| (false, format!("Invalid uploaded asset JSON: {e}")))?;

        if dto.size != chunk.size {
            return Err((
                true,
                format!(
                    "Uploaded asset size mismatch for {}: local {} != remote {}",
                    chunk.filename, chunk.size, dto.size
                ),
            ));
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
            let safe_name = validate_single_filename(&part.filename)?;
            let out_path = dest_dir.join(&safe_name);
            let (url, attach_token) = match part.asset_id {
                Some(id) => (
                    format!(
                        "{}/repos/{}/{}/releases/assets/{id}",
                        self.api_base,
                        url_encode_component(owner),
                        url_encode_component(repo)
                    ),
                    true,
                ),
                None => {
                    let dl = part.download_url.clone().ok_or_else(|| {
                        AgySyncError::Transfer(format!(
                            "Missing asset_id/download_url for {safe_name}"
                        ))
                    })?;
                    let send_auth = dl.starts_with(&self.api_base)
                        || is_allowed_https_url(&dl, &["api.github.com", "github.com"]);
                    (dl, send_auth)
                }
            };

            let mut last_err = String::new();
            let mut ok = false;
            for attempt in 0..3u32 {
                if attempt > 0 {
                    thread::sleep(Duration::from_millis(500 * (1u64 << attempt)));
                }
                match self.download_single_asset(
                    &url,
                    &out_path,
                    &part.sha256,
                    if attach_token { Some(token) } else { None },
                ) {
                    Ok(()) => {
                        ok = true;
                        break;
                    }
                    Err((retryable, msg)) => {
                        last_err = msg;
                        if !retryable {
                            break;
                        }
                    }
                }
            }
            if !ok {
                return Err(AgySyncError::Transfer(format!(
                    "Failed to download {safe_name} after retries: {last_err}"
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
        token: Option<&str>,
    ) -> std::result::Result<(), (bool, String)> {
        let mut req = self
            .http
            .get(url)
            .header("Accept", "application/octet-stream")
            .header("X-GitHub-Api-Version", "2022-11-28");
        if let Some(tok) = token {
            req = req.bearer_auth(tok);
        }
        let mut resp = req
            .send()
            .map_err(|e| (true, format!("Download request failed: {e}")))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().unwrap_or_default();
            let retryable = status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS;
            return Err((retryable, format!("Asset download returned HTTP {status}: {body}")));
        }

        let tmp_path = out_path.with_extension("downloading");
        let stream_res = (|| -> io::Result<()> {
            let file = File::create(&tmp_path)?;
            let mut writer = BufWriter::with_capacity(256 * 1024, file);
            io::copy(&mut resp, &mut writer)?;
            writer.flush()?;
            Ok(())
        })();
        if let Err(e) = stream_res {
            let _ = fs::remove_file(&tmp_path);
            return Err((true, format!("Failed streaming download: {e}")));
        }

        let actual = sha256_file(&tmp_path).map_err(|e| (false, e.to_string()))?;
        if !actual.eq_ignore_ascii_case(expected_sha256) {
            let _ = fs::remove_file(&tmp_path);
            return Err((
                true,
                format!(
                    "Downloaded asset SHA-256 mismatch: expected {expected_sha256}, got {actual}"
                ),
            ));
        }

        if let Err(e) = fs::rename(&tmp_path, out_path) {
            if out_path.exists() {
                let _ = fs::remove_file(out_path);
                if let Err(e2) = fs::rename(&tmp_path, out_path) {
                    let _ = fs::remove_file(&tmp_path);
                    return Err((false, AgySyncError::io_path(out_path, e2).to_string()));
                }
            } else {
                let _ = fs::remove_file(&tmp_path);
                return Err((false, AgySyncError::io_path(out_path, e).to_string()));
            }
        }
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
            "{}/repos/{}/{}/releases/{}",
            self.api_base,
            url_encode_component(owner),
            url_encode_component(repo),
            gh_ref.release_id
        );
        let resp = self
            .http
            .delete(&rel_url)
            .timeout(Duration::from_secs(30))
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
            "{}/repos/{}/{}/git/refs/tags/{}",
            self.api_base,
            url_encode_component(owner),
            url_encode_component(repo),
            url_encode_component(&gh_ref.release_tag)
        );
        let _ = self
            .http
            .delete(&tag_url)
            .timeout(Duration::from_secs(30))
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
        let enc_owner = url_encode_component(owner);
        let enc_repo = url_encode_component(repo);
        let fallback_repo_url = format!("https://github.com/{enc_owner}/{enc_repo}");
        let repo_api = format!("{}/repos/{enc_owner}/{enc_repo}", self.api_base);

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

        let pages_api = format!("{}/repos/{enc_owner}/{enc_repo}/pages", self.api_base);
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

/// Returns true if `remote_url` genuinely points to `github.com`.
pub fn is_github_remote_url(remote_url: &str) -> bool {
    let trimmed = remote_url.trim();
    if trimmed.to_ascii_lowercase().starts_with("git@github.com:") {
        return true;
    }
    if let Ok(parsed) = Url::parse(trimmed) {
        if matches!(parsed.scheme(), "http" | "https" | "ssh" | "git") {
            return matches!(
                parsed.host_str().map(|h| h.to_ascii_lowercase()).as_deref(),
                Some("github.com")
            );
        }
    }
    false
}

/// Extract `(owner, repo)` from a GitHub HTTPS/SSH remote URL (or local mock `.../owner/repo` path).
pub fn parse_github_owner_repo(remote_url: &str) -> Result<(String, String)> {
    let trimmed = remote_url.trim();
    let path_part = if let Some(rest) = trimmed
        .strip_prefix("git@github.com:")
        .or_else(|| trimmed.strip_prefix("ssh://git@github.com/"))
    {
        rest.trim_end_matches('/').trim_end_matches(".git").to_string()
    } else if let Some(parsed) = Url::parse(trimmed)
        .ok()
        .filter(|u| matches!(u.scheme(), "http" | "https" | "ssh" | "git"))
    {
        let host = parsed
            .host_str()
            .map(|h| h.to_ascii_lowercase())
            .unwrap_or_default();
        if host != "github.com" {
            return Err(AgySyncError::Transfer(format!(
                "Remote URL host '{host}' is not github.com"
            )));
        }
        parsed
            .path()
            .trim_start_matches('/')
            .trim_end_matches('/')
            .trim_end_matches(".git")
            .to_string()
    } else if !trimmed.contains("://") {
        // Local filesystem mock remote formatted as `.../owner/repo(.git)` (including Windows `C:\...`).
        let norm = trimmed
            .replace('\\', "/")
            .trim_end_matches('/')
            .trim_end_matches(".git")
            .to_string();
        let parts: Vec<&str> = norm.rsplit('/').take(2).collect();
        if parts.len() == 2 && !parts[0].is_empty() && !parts[1].is_empty() {
            return Ok((parts[1].to_string(), parts[0].to_string()));
        }
        return Err(AgySyncError::Transfer(format!(
            "Could not extract GitHub owner/repo from remote URL: {remote_url}"
        )));
    } else {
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

pub(crate) fn url_encode_component(s: &str) -> String {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_github_remotes_and_rejects_spoofed_hosts() {
        assert!(is_github_remote_url("https://github.com/org/repo.git"));
        assert!(is_github_remote_url("git@github.com:org/repo.git"));
        assert!(!is_github_remote_url("https://evil.com/github.com/org/repo.git"));
        assert!(!is_github_remote_url(r"C:\Users\demo\org\repo.git"));

        assert_eq!(
            parse_github_owner_repo("https://github.com/org/repo.git").unwrap(),
            ("org".to_string(), "repo".to_string())
        );
        assert_eq!(
            parse_github_owner_repo(r"C:\Users\demo\owner\vault.git").unwrap(),
            ("owner".to_string(), "vault".to_string())
        );
        assert!(parse_github_owner_repo("https://evil.com/github.com/org/repo.git").is_err());
    }
}
