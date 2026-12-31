use crate::auth::USER_AGENT;
use crate::config::{is_allowed_https_url, validate_single_filename};
use crate::error::{AgySyncError, Result};
use crate::manifest::sha256_file;
use crate::models::GofileBundleRef;
use crate::providers::github_releases::url_encode_component;
use reqwest::blocking::multipart::{Form, Part};
use reqwest::blocking::Client;
use serde::Deserialize;
use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

pub const GOFILE_API_BASE: &str = "https://api.gofile.io";

#[derive(Debug, Clone)]
pub struct GofileClient {
    http: Client,
    api_base: String,
    upload_url_override: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GofileDownloadOutcome {
    Downloaded(PathBuf),
    /// Gofile free tier restricted direct automated download; GUI/CLI should open `download_page`
    /// in browser and watch Downloads folder for `expected_filename`.
    ManualBrowserFallback {
        download_page: String,
        expected_filename: String,
        reason: String,
    },
}

impl GofileClient {
    pub fn new() -> Result<Self> {
        Self::with_endpoints(GOFILE_API_BASE, None)
    }

    pub fn with_endpoints(
        api_base: impl Into<String>,
        upload_url_override: Option<String>,
    ) -> Result<Self> {
        let http = Client::builder()
            .user_agent(USER_AGENT)
            .connect_timeout(Duration::from_secs(30))
            .build()
            .map_err(|e| AgySyncError::Transfer(format!("Failed to build Gofile HTTP client: {e}")))?;

        Ok(Self {
            http,
            api_base: api_base.into().trim_end_matches('/').to_string(),
            upload_url_override,
        })
    }

    /// Query Gofile for the optimal free upload server (`GET /servers`).
    pub fn pick_best_server(&self) -> Result<String> {
        let url = format!("{}/servers", self.api_base);
        let resp = self
            .http
            .get(&url)
            .send()
            .map_err(|e| AgySyncError::Transfer(format!("Gofile /servers request failed: {e}")))?;

        if !resp.status().is_success() {
            return Err(AgySyncError::Transfer(format!(
                "Gofile /servers returned HTTP {}",
                resp.status()
            )));
        }

        #[derive(Deserialize)]
        struct ServerItem {
            name: String,
        }
        #[derive(Deserialize)]
        struct ServersData {
            servers: Vec<ServerItem>,
        }
        #[derive(Deserialize)]
        struct ServersResp {
            status: String,
            data: ServersData,
        }

        let parsed: ServersResp = resp
            .json()
            .map_err(|e| AgySyncError::Transfer(format!("Invalid Gofile /servers JSON: {e}")))?;

        if parsed.status != "ok" {
            return Err(AgySyncError::Transfer(format!(
                "Gofile /servers returned status '{}'",
                parsed.status
            )));
        }

        parsed
            .data
            .servers
            .into_iter()
            .next()
            .map(|s| s.name)
            .ok_or_else(|| AgySyncError::Transfer("Gofile returned empty server list".to_string()))
    }

    /// Upload a file to Gofile free tier via streaming multipart form, returning the public
    /// `download_page`, `folder_id`, `file_id`, and `guest_token` for future replacement cleanup.
    pub fn upload_file(
        &self,
        file_path: &Path,
        existing_folder_id: Option<&str>,
        existing_guest_token: Option<&str>,
    ) -> Result<GofileBundleRef> {
        let upload_url = match &self.upload_url_override {
            Some(u) => u.clone(),
            None => {
                let server = self.pick_best_server()?;
                if server.is_empty()
                    || !server
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
                {
                    return Err(AgySyncError::Transfer(format!(
                        "Gofile returned invalid upload server name: '{server}'"
                    )));
                }
                format!("https://{server}.gofile.io/contents/uploadfile")
            }
        };

        let filename = file_path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "archive.tar.zst".to_string());

        let part = Part::file(file_path)
            .map_err(|e| AgySyncError::io_path(file_path, e))?
            .file_name(filename);

        let mut form = Form::new().part("file", part);
        if let Some(folder) = existing_folder_id {
            form = form.text("folderId", folder.to_string());
        }

        let mut req = self.http.post(&upload_url).multipart(form);
        if let Some(tok) = existing_guest_token {
            req = req.bearer_auth(tok);
        }

        let resp = req
            .send()
            .map_err(|e| AgySyncError::Transfer(format!("Gofile upload failed: {e}")))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().unwrap_or_default();
            return Err(AgySyncError::Transfer(format!(
                "Gofile upload returned HTTP {status}: {body}"
            )));
        }

        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct UploadData {
            download_page: String,
            parent_folder: String,
            id: String,
            #[serde(default)]
            guest_token: Option<String>,
        }
        #[derive(Deserialize)]
        struct UploadResp {
            status: String,
            data: UploadData,
        }

        let parsed: UploadResp = resp
            .json()
            .map_err(|e| AgySyncError::Transfer(format!("Invalid Gofile upload JSON: {e}")))?;

        if parsed.status != "ok" {
            return Err(AgySyncError::Transfer(format!(
                "Gofile upload status error: {}",
                parsed.status
            )));
        }

        let guest_token = parsed
            .data
            .guest_token
            .or_else(|| existing_guest_token.map(str::to_string))
            .unwrap_or_default();

        Ok(GofileBundleRef {
            download_page: parsed.data.download_page,
            folder_id: parsed.data.parent_folder,
            file_id: parsed.data.id,
            guest_token,
        })
    }

    /// Delete a previous Gofile file/folder using its persisted `guest_token`.
    pub fn delete_previous_bundle(&self, gofile_ref: &GofileBundleRef) -> Result<()> {
        if gofile_ref.guest_token.is_empty() || gofile_ref.file_id.is_empty() {
            return Ok(());
        }
        let url = format!("{}/contents", self.api_base);
        let resp = self
            .http
            .delete(&url)
            .bearer_auth(&gofile_ref.guest_token)
            .json(&serde_json::json!({
                "contentsId": gofile_ref.file_id
            }))
            .send()
            .map_err(|e| AgySyncError::Transfer(format!("Gofile delete request failed: {e}")))?;

        if !resp.status().is_success() && resp.status().as_u16() != 404 {
            let status = resp.status();
            let body = resp.text().unwrap_or_default();
            return Err(AgySyncError::Transfer(format!(
                "Gofile delete returned HTTP {status}: {body}"
            )));
        }
        if resp.status().is_success() {
            if let Ok(val) = resp.json::<serde_json::Value>() {
                if let Some(st) = val.get("status").and_then(|v| v.as_str()) {
                    if st != "ok" {
                        return Err(AgySyncError::Transfer(format!(
                            "Gofile delete returned status '{st}'"
                        )));
                    }
                }
            }
        }
        Ok(())
    }

    /// Attempt direct automated download from Gofile using metadata in `transfers.json`.
    /// Falls back cleanly to `ManualBrowserFallback` if Gofile restricts direct free-tier downloads.
    pub fn download_file_or_fallback(
        &self,
        gofile_ref: &GofileBundleRef,
        expected_filename: &str,
        expected_sha256: &str,
        dest_dir: &Path,
    ) -> Result<GofileDownloadOutcome> {
        fs::create_dir_all(dest_dir).map_err(|e| AgySyncError::io_path(dest_dir, e))?;
        let safe_name = validate_single_filename(expected_filename)?;

        let meta_url = format!(
            "{}/contents/{}",
            self.api_base,
            url_encode_component(&gofile_ref.folder_id)
        );
        let mut req = self.http.get(&meta_url);
        if !gofile_ref.guest_token.is_empty() {
            req = req.bearer_auth(&gofile_ref.guest_token);
        }

        let resp = match req.send() {
            Ok(r) if r.status().is_success() => r,
            Ok(r) => {
                return Ok(GofileDownloadOutcome::ManualBrowserFallback {
                    download_page: gofile_ref.download_page.clone(),
                    expected_filename: expected_filename.to_string(),
                    reason: format!("Gofile API returned HTTP {}", r.status()),
                });
            }
            Err(e) => {
                return Ok(GofileDownloadOutcome::ManualBrowserFallback {
                    download_page: gofile_ref.download_page.clone(),
                    expected_filename: expected_filename.to_string(),
                    reason: format!("Could not reach Gofile API: {e}"),
                });
            }
        };

        let val: serde_json::Value = match resp.json() {
            Ok(v) => v,
            Err(e) => {
                return Ok(GofileDownloadOutcome::ManualBrowserFallback {
                    download_page: gofile_ref.download_page.clone(),
                    expected_filename: expected_filename.to_string(),
                    reason: format!("Unparseable Gofile metadata: {e}"),
                });
            }
        };

        let direct_link = val
            .pointer(&format!("/data/children/{}/link", gofile_ref.file_id))
            .and_then(|v| v.as_str())
            .or_else(|| val.pointer("/data/directLink").and_then(|v| v.as_str()));

        let Some(link) = direct_link else {
            return Ok(GofileDownloadOutcome::ManualBrowserFallback {
                download_page: gofile_ref.download_page.clone(),
                expected_filename: safe_name,
                reason: "Gofile free tier requires opening the download page in browser".to_string(),
            });
        };

        if !is_allowed_https_url(link, &[".gofile.io"]) {
            return Ok(GofileDownloadOutcome::ManualBrowserFallback {
                download_page: gofile_ref.download_page.clone(),
                expected_filename: safe_name,
                reason: "Gofile direct link did not pass HTTPS host verification".to_string(),
            });
        }

        let out_path = dest_dir.join(&safe_name);
        let tmp_path = out_path.with_extension("downloading");
        let mut dl_req = self.http.get(link);
        if !gofile_ref.guest_token.is_empty() {
            dl_req = dl_req.header("Cookie", format!("accountToken={}", gofile_ref.guest_token));
        }

        let mut dl_resp = match dl_req.send() {
            Ok(r) if r.status().is_success() => r,
            Ok(r) => {
                return Ok(GofileDownloadOutcome::ManualBrowserFallback {
                    download_page: gofile_ref.download_page.clone(),
                    expected_filename: safe_name,
                    reason: format!("Gofile direct link returned HTTP {}", r.status()),
                });
            }
            Err(e) => {
                return Ok(GofileDownloadOutcome::ManualBrowserFallback {
                    download_page: gofile_ref.download_page.clone(),
                    expected_filename: safe_name,
                    reason: e.to_string(),
                });
            }
        };

        let stream_res = (|| -> io::Result<()> {
            let file = File::create(&tmp_path)?;
            let mut writer = BufWriter::with_capacity(256 * 1024, file);
            io::copy(&mut dl_resp, &mut writer)?;
            writer.flush()?;
            Ok(())
        })();
        if let Err(e) = stream_res {
            let _ = fs::remove_file(&tmp_path);
            return Err(AgySyncError::Transfer(format!("Gofile stream failed: {e}")));
        }

        let actual = sha256_file(&tmp_path)?;
        if !expected_sha256.is_empty() && !actual.eq_ignore_ascii_case(expected_sha256) {
            let _ = fs::remove_file(&tmp_path);
            return Ok(GofileDownloadOutcome::ManualBrowserFallback {
                download_page: gofile_ref.download_page.clone(),
                expected_filename: safe_name,
                reason: "Direct response was not the expected archive (browser page required)".to_string(),
            });
        }

        if let Err(e) = fs::rename(&tmp_path, &out_path) {
            if out_path.exists() {
                let _ = fs::remove_file(out_path.as_path());
                fs::rename(&tmp_path, &out_path).map_err(|e2| {
                    let _ = fs::remove_file(&tmp_path);
                    AgySyncError::io_path(&out_path, e2)
                })?;
            } else {
                let _ = fs::remove_file(&tmp_path);
                return Err(AgySyncError::io_path(&out_path, e));
            }
        }
        Ok(GofileDownloadOutcome::Downloaded(out_path))
    }
}

/// Temporarily watch the user's Downloads folder until `expected_filename` finishes downloading
/// (size stabilizes and matches `expected_sha256`), used after opening Gofile in browser.
pub fn watch_downloads_for_file(
    downloads_dir: &Path,
    expected_filename: &str,
    expected_sha256: &str,
    timeout: Duration,
) -> Result<Option<PathBuf>> {
    let deadline = Instant::now() + timeout;
    let safe_name = validate_single_filename(expected_filename)?;
    let candidate = downloads_dir.join(safe_name);

    while Instant::now() < deadline {
        if candidate.is_file() {
            if let Ok(hash) = sha256_file(&candidate) {
                if expected_sha256.is_empty() || hash.eq_ignore_ascii_case(expected_sha256) {
                    return Ok(Some(candidate));
                }
            }
        }
        thread::sleep(Duration::from_millis(500));
    }

    Ok(None)
}
