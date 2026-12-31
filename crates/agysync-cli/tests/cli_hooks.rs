use agysync_core::config::{save_config, AppPaths};
use agysync_core::models::{SyncConfig, UploadJobStatus, WorkspaceMapping};
use agysync_core::providers::load_transfers_manifest;
use agysync_core::queue::load_upload_queue;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tempfile::TempDir;

fn cli_cmd(tmp: &TempDir) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_agysync-cli"));
    cmd.env("AGYSYNC_HOME", tmp.path().join("home"))
        .env("AGYSYNC_GEMINI_DIR", tmp.path().join("home/.gemini"))
        .env("AGYSYNC_DIR", tmp.path().join("home/.agysync"))
        .env("AGYSYNC_NO_COMPANION_GUI", "1");
    cmd
}

#[test]
fn cli_hook_mode_outputs_valid_protojson_and_detached_push_is_fast() {
    let tmp = TempDir::new().unwrap();
    fs::create_dir_all(tmp.path().join("home/.gemini/antigravity/knowledge")).unwrap();
    fs::write(
        tmp.path().join("home/.gemini/antigravity/knowledge/hello.md"),
        "# Hello\n",
    )
    .unwrap();

    // 1. Install hooks + global Skill
    let out = cli_cmd(&tmp).arg("install-hooks").output().unwrap();
    assert!(out.status.success());
    assert!(tmp
        .path()
        .join("home/.gemini/config/skills/agysync/SKILL.md")
        .is_file());

    // 2. Pull in hook mode -> strictly `{}` on stdout, exit 0
    let pull_out = cli_cmd(&tmp)
        .args(["pull", "--hook-event", "session-start", "--quiet"])
        .output()
        .unwrap();
    assert!(pull_out.status.success());
    assert_eq!(String::from_utf8_lossy(&pull_out.stdout).trim(), "{}");

    // 3. Detached push in hook mode -> strictly `{}` on stdout, exit 0, fast return
    let start = Instant::now();
    let push_out = cli_cmd(&tmp)
        .args(["push", "--detached", "--hook-event", "stop", "--quiet"])
        .output()
        .unwrap();
    let elapsed = start.elapsed();
    assert!(push_out.status.success());
    assert_eq!(String::from_utf8_lossy(&push_out.stdout).trim(), "{}");
    assert!(
        elapsed.as_millis() < 1500,
        "detached push took too long: {elapsed:?}"
    );

    // 4. Uninstall cleanup removes hooks AND SKILL.md while leaving knowledge/ intact!
    let un_out = cli_cmd(&tmp).arg("uninstall-cleanup").output().unwrap();
    assert!(un_out.status.success());
    assert!(!tmp
        .path()
        .join("home/.gemini/config/skills/agysync/SKILL.md")
        .exists());
    assert!(tmp
        .path()
        .join("home/.gemini/antigravity/knowledge/hello.md")
        .is_file());
}

#[test]
fn detached_worker_continues_after_session_end_and_updates_transfers_json() {
    let tmp = TempDir::new().unwrap();

    // Start local mock GitHub Releases server
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");
    let base_for_thread = base_url.clone();
    let next_rel = Arc::new(AtomicU64::new(700));
    let next_asset = Arc::new(AtomicU64::new(900));

    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut hdr = Vec::new();
            let mut b = [0u8; 1];
            while stream.read_exact(&mut b).is_ok() {
                hdr.push(b[0]);
                if hdr.ends_with(b"\r\n\r\n") {
                    break;
                }
            }
            let hdr_str = String::from_utf8_lossy(&hdr).to_string();
            let first = hdr_str.lines().next().unwrap_or("").to_string();
            let clen: usize = hdr_str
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
            let mut body = vec![0u8; clen];
            if clen > 0 {
                let _ = stream.read_exact(&mut body);
            }

            let (status, resp_body) = if first.starts_with("POST /repos/") && first.contains("/releases ") {
                let id = next_rel.fetch_add(1, Ordering::SeqCst);
                let parsed: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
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
            } else if first.starts_with("POST /upload/releases/") {
                let aid = next_asset.fetch_add(1, Ordering::SeqCst);
                (
                    "201 Created",
                    serde_json::json!({
                        "id": aid,
                        "size": body.len(),
                        "browser_download_url": format!("{base_for_thread}/dl/{aid}")
                    })
                    .to_string(),
                )
            } else {
                ("204 No Content", String::new())
            };

            let resp = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                resp_body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
        }
    });

    // Bare Git remote for Vault
    let bare = tmp.path().join("owner").join("vault.git");
    fs::create_dir_all(bare.parent().unwrap()).unwrap();
    assert!(Command::new("git")
        .args(["init", "--bare"])
        .arg(&bare)
        .output()
        .unwrap()
        .status
        .success());

    let paths = AppPaths::from_roots(
        tmp.path().join("home"),
        tmp.path().join("home/.gemini"),
        tmp.path().join("home/.agysync"),
    );

    let proj_dir = tmp.path().join("work_project");
    fs::create_dir_all(&proj_dir).unwrap();
    fs::write(proj_dir.join("index.ts"), "export const ok = true;\n").unwrap();

    let mut cfg = SyncConfig::default();
    cfg.git.remote_url = Some(bare.to_string_lossy().to_string());
    cfg.transfers.auto_upload_on_close = false; // let Stop mark dirty, then SessionEnd launch detached worker
    cfg.workspaces.push(WorkspaceMapping {
        alias: "work-proj".to_string(),
        local_path: proj_dir.clone(),
        project_id: Some("proj_detached0001".to_string()),
        last_synced_sha256: None,
        last_synced_at_unix_secs: None,
    });
    save_config(&paths, &cfg).unwrap();

    // 1. Fire Stop hook with stdin payload -> marks work_project dirty & emits `{}`
    let mut stop_child = cli_cmd(&tmp)
        .args(["hook-stop", "--quiet"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let payload = serde_json::json!({
        "workspacePaths": [proj_dir],
        "fullyIdle": true
    })
    .to_string();
    stop_child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(payload.as_bytes())
        .unwrap();
    let stop_out = stop_child.wait_with_output().unwrap();
    assert!(stop_out.status.success());
    assert_eq!(String::from_utf8_lossy(&stop_out.stdout).trim(), "{}");

    // 2. Fire SessionEnd -> parent exits quickly with `{}` while detached worker completes upload!
    let se_out = cli_cmd(&tmp)
        .args(["session-end", "--hook-event", "session-end", "--quiet"])
        .env("AGYSYNC_GITHUB_TOKEN", "tok_detached_test")
        .env("AGYSYNC_TEST_GITHUB_API", &base_url)
        .env("AGYSYNC_TEST_GITHUB_UPLOAD", &base_url)
        .output()
        .unwrap();
    assert!(se_out.status.success());
    assert_eq!(String::from_utf8_lossy(&se_out.stdout).trim(), "{}");

    // 3. Poll upload_queue.json & vault/transfers.json until detached worker finishes!
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut completed = false;
    while Instant::now() < deadline {
        if let Ok(q) = load_upload_queue(&paths) {
            if let Some(job) = q.jobs.iter().find(|j| j.project_id == "proj_detached0001") {
                if job.status == UploadJobStatus::Done {
                    completed = true;
                    break;
                }
                if job.status == UploadJobStatus::Failed {
                    panic!("detached worker job failed: {:?}", job.last_error);
                }
            }
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    assert!(completed, "detached worker did not complete upload within timeout");

    let transfers = load_transfers_manifest(&paths).unwrap();
    assert!(
        transfers
            .bundles
            .values()
            .any(|b| b.project_id == "proj_detached0001"),
        "transfers.json must contain the bundle uploaded by detached worker"
    );
}
