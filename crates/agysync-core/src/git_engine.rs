use crate::config::redact_sensitive_text;
#[cfg(target_os = "windows")]
use crate::config::CREATE_NO_WINDOW;
use crate::error::{AgySyncError, Result};
use crate::vault_sync::Clock;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;

const MAX_BACKUP_BRANCHES: usize = 10;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitSummary {
    pub hash: String,
    pub timestamp: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PushOutcome {
    Pushed,
    NoRemote,
    OfflineOrFailed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PullOutcome {
    UpToDateOrPulled,
    NoRemote,
    RemoteEmpty,
    OfflineOrFailed(String),
    RebaseRecovered { backup_branch: String },
}

/// Safe wrapper over system `git` operating strictly inside `~/.agysync/vault/`.
/// Never persists OAuth/PAT tokens inside `.git/config`; injects ephemeral HTTP headers per call.
#[derive(Debug, Clone)]
pub struct GitEngine {
    vault_dir: PathBuf,
}

impl GitEngine {
    pub fn new(vault_dir: impl Into<PathBuf>) -> Self {
        Self {
            vault_dir: vault_dir.into(),
        }
    }

    pub fn vault_dir(&self) -> &Path {
        &self.vault_dir
    }

    /// Verify `git` binary is available and return its version string.
    pub fn check_git_version() -> Result<String> {
        let mut cmd = base_git_command(None);
        cmd.arg("--version");
        let out = cmd
            .output()
            .map_err(|e| AgySyncError::Git(format!("git binary not found: {e}")))?;
        if !out.status.success() {
            return Err(AgySyncError::Git(stderr_or_stdout(&out)));
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    pub fn is_repo(&self) -> bool {
        self.vault_dir.join(".git").exists()
    }

    /// Initialize the Vault as a Git repository if needed and configure `origin` if supplied.
    pub fn ensure_initialized(&self, branch: &str, remote_url: Option<&str>) -> Result<()> {
        std::fs::create_dir_all(&self.vault_dir)
            .map_err(|e| AgySyncError::io_path(&self.vault_dir, e))?;

        if !self.is_repo() {
            let out = self.run_git(&["init", "-b", branch], None)?;
            if !out.status.success() {
                // Fallback for older git versions without `-b`
                self.run_git_checked(&["init"], None)?;
                let _ = self.run_git(&["checkout", "-B", branch], None);
            }
        }

        // Ensure local repo commit identity exists so automated commits never fail on fresh OSes.
        if self.get_config("user.name").is_none() {
            self.run_git_checked(&["config", "user.name", "agysync"], None)?;
        }
        if self.get_config("user.email").is_none() {
            self.run_git_checked(&["config", "user.email", "agysync@local"], None)?;
        }
        // Keep Vault bytes deterministic across Windows/Linux/macOS so SHA-256 manifests match.
        self.run_git_checked(&["config", "core.autocrlf", "false"], None)?;

        if let Some(url) = remote_url {
            self.set_remote_origin(url)?;
        }

        Ok(())
    }

    /// Clone an existing remote into an empty Vault, or initialize and bind `origin`.
    pub fn clone_or_init(
        &self,
        remote_url: &str,
        branch: &str,
        token: Option<&str>,
    ) -> Result<()> {
        if self.is_repo() {
            self.set_remote_origin(remote_url)?;
            return Ok(());
        }

        let dir_is_empty = !self.vault_dir.exists()
            || std::fs::read_dir(&self.vault_dir)
                .map(|mut d| d.next().is_none())
                .unwrap_or(false);

        if dir_is_empty {
            let existed_before = self.vault_dir.exists();
            if let Some(parent) = self.vault_dir.parent() {
                std::fs::create_dir_all(parent).map_err(|e| AgySyncError::io_path(parent, e))?;
            }
            let mut cmd = base_git_command(token);
            cmd.arg("clone")
                .arg("--branch")
                .arg(branch)
                .arg("--single-branch")
                .arg(remote_url)
                .arg(&self.vault_dir);
            let out = cmd
                .output()
                .map_err(|e| AgySyncError::Git(format!("failed to invoke git clone: {e}")))?;
            if out.status.success() {
                // Ensure identity is configured inside cloned repo too.
                self.ensure_initialized(branch, Some(remote_url))?;
                return Ok(());
            }
            // Remove partial directory left by failed clone before initializing cleanly.
            if !existed_before && self.vault_dir.exists() {
                let _ = std::fs::remove_dir_all(&self.vault_dir);
            }
        }

        // Fallback: initialize locally and point origin to remote (e.g., brand-new empty repo).
        self.ensure_initialized(branch, Some(remote_url))
    }

    pub fn set_remote_origin(&self, remote_url: &str) -> Result<()> {
        let existing = self.get_remote_url();
        match existing {
            Some(ref cur) if cur == remote_url => Ok(()),
            Some(_) => self.run_git_checked(&["remote", "set-url", "origin", remote_url], None),
            None => self.run_git_checked(&["remote", "add", "origin", remote_url], None),
        }
    }

    pub fn get_remote_url(&self) -> Option<String> {
        let out = self.run_git(&["remote", "get-url", "origin"], None).ok()?;
        if out.status.success() {
            let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !s.is_empty() {
                return Some(s);
            }
        }
        None
    }

    /// Stage all changes in Vault and commit if anything changed. Returns `true` if committed.
    pub fn commit_all(&self, message: &str) -> Result<bool> {
        self.run_git_checked(&["add", "-A"], None)?;
        let status = self.run_git(&["status", "--porcelain"], None)?;
        if !status.status.success() {
            return Err(AgySyncError::Git(stderr_or_stdout(&status)));
        }
        if String::from_utf8_lossy(&status.stdout).trim().is_empty() {
            return Ok(false);
        }
        self.run_git_checked(&["commit", "-m", message], None)?;
        Ok(true)
    }

    /// Push local branch to `origin`. Returns `OfflineOrFailed` on network/remote failures
    /// so caller can queue `pending_remote_push = true` without losing local commits.
    pub fn push(&self, branch: &str, token: Option<&str>) -> Result<PushOutcome> {
        if self.get_remote_url().is_none() {
            return Ok(PushOutcome::NoRemote);
        }
        if !self.has_head_commit() {
            return Ok(PushOutcome::Pushed);
        }

        let out = self.run_git(&["push", "-u", "origin", branch], token)?;
        if out.status.success() {
            Ok(PushOutcome::Pushed)
        } else {
            Ok(PushOutcome::OfflineOrFailed(stderr_or_stdout(&out)))
        }
    }

    /// Pull remote changes using `--rebase`. If a rebase conflict occurs, aborts cleanly,
    /// preserves local commits on `backup/<host>-<timestamp>`, and resets to `origin/<branch>`.
    pub fn pull_rebase(
        &self,
        branch: &str,
        host: &str,
        clock: &dyn Clock,
        token: Option<&str>,
    ) -> Result<PullOutcome> {
        if self.get_remote_url().is_none() {
            return Ok(PullOutcome::NoRemote);
        }

        // Fetch first so we can cleanly distinguish offline errors vs empty remote vs real commits.
        let fetch = self.run_git(&["fetch", "origin"], token)?;
        if !fetch.status.success() {
            return Ok(PullOutcome::OfflineOrFailed(stderr_or_stdout(&fetch)));
        }

        let remote_ref = format!("refs/remotes/origin/{branch}");
        let remote_exists = self
            .run_git(&["show-ref", "--verify", "--quiet", &remote_ref], None)?
            .status
            .success();
        if !remote_exists {
            return Ok(PullOutcome::RemoteEmpty);
        }

        // If local repo has no commits yet, fast-forward/checkout origin/<branch>.
        if !self.has_head_commit() {
            self.run_git_checked(&["checkout", "-B", branch, &format!("origin/{branch}")], None)?;
            return Ok(PullOutcome::UpToDateOrPulled);
        }

        let pre_rebase_head = self.head_sha();
        let rebase = self.run_git(&["rebase", "--autostash", &format!("origin/{branch}")], None)?;
        if rebase.status.success() {
            return Ok(PullOutcome::UpToDateOrPulled);
        }

        // Rebase failed -> abort, preserve local commits on backup/<host>-<ts>, restore clean state.
        let _ = self.run_git(&["rebase", "--abort"], None);
        let safe_host = sanitize_branch_segment(host);
        let ts = clock.now().format("%Y%m%dT%H%M%SZ");
        let backup_branch = format!("backup/{safe_host}-{ts}");

        // Preserve any uncommitted/untracked files before resetting so work is never silently wiped.
        let dirty = self
            .run_git(&["status", "--porcelain"], None)
            .map(|o| o.status.success() && !String::from_utf8_lossy(&o.stdout).trim().is_empty())
            .unwrap_or(false);
        if dirty {
            let _ = self.run_git(&["stash", "push", "-u", "-m", &backup_branch], None);
        }

        if let Some(sha) = pre_rebase_head {
            let _ = self.run_git(&["branch", "-f", &backup_branch, &sha], None);
            self.prune_old_backup_branches(MAX_BACKUP_BRANCHES);
        }
        self.run_git_checked(&["reset", "--hard", &format!("origin/{branch}")], None)?;

        Ok(PullOutcome::RebaseRecovered { backup_branch })
    }

    /// Return up to `limit` most recent commits in the Vault for status/GUI history view.
    pub fn recent_commits(&self, limit: usize) -> Result<Vec<CommitSummary>> {
        if !self.is_repo() || !self.has_head_commit() {
            return Ok(Vec::new());
        }
        let max_arg = format!("-n{limit}");
        let out = self.run_git(&["log", &max_arg, "--format=%h%x1f%cI%x1f%s"], None)?;
        if !out.status.success() {
            return Ok(Vec::new());
        }
        let mut items = Vec::new();
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            let mut parts = line.splitn(3, '\x1f');
            if let (Some(hash), Some(timestamp), Some(message)) =
                (parts.next(), parts.next(), parts.next())
            {
                items.push(CommitSummary {
                    hash: hash.to_string(),
                    timestamp: timestamp.to_string(),
                    message: message.to_string(),
                });
            }
        }
        Ok(items)
    }

    pub fn has_head_commit(&self) -> bool {
        self.run_git(&["rev-parse", "--verify", "HEAD"], None)
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    fn head_sha(&self) -> Option<String> {
        let out = self.run_git(&["rev-parse", "HEAD"], None).ok()?;
        if out.status.success() {
            Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
        } else {
            None
        }
    }

    fn get_config(&self, key: &str) -> Option<String> {
        let out = self.run_git(&["config", "--get", key], None).ok()?;
        if out.status.success() {
            let v = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !v.is_empty() {
                return Some(v);
            }
        }
        None
    }

    fn prune_old_backup_branches(&self, keep: usize) {
        let Ok(out) = self.run_git(
            &[
                "for-each-ref",
                "--sort=-committerdate",
                "--format=%(refname:short)",
                "refs/heads/backup/",
            ],
            None,
        ) else {
            return;
        };
        if !out.status.success() {
            return;
        }
        for old_branch in String::from_utf8_lossy(&out.stdout).lines().skip(keep) {
            let trimmed = old_branch.trim();
            if trimmed.starts_with("backup/") {
                let _ = self.run_git(&["branch", "-D", trimmed], None);
            }
        }
    }

    fn run_git(&self, args: &[&str], token: Option<&str>) -> Result<Output> {
        let mut cmd = base_git_command(token);
        cmd.current_dir(&self.vault_dir).args(args);
        cmd.output()
            .map_err(|e| AgySyncError::Git(format!("failed to execute git {:?}: {e}", args)))
    }

    fn run_git_checked(&self, args: &[&str], token: Option<&str>) -> Result<()> {
        let out = self.run_git(args, token)?;
        if out.status.success() {
            Ok(())
        } else {
            Err(AgySyncError::Git(format!(
                "git {:?} failed: {}",
                args,
                stderr_or_stdout(&out)
            )))
        }
    }
}

fn base_git_command(token: Option<&str>) -> Command {
    let mut cmd = Command::new("git");
    cmd.env("GIT_TERMINAL_PROMPT", "0");
    cmd.env("GCM_INTERACTIVE", "never");
    // Preserve raw Vault line endings across Windows/Linux/macOS (Git for Windows defaults to
    // core.autocrlf=true globally, which rewrites LF blobs to CRLF on clone and causes false conflicts).
    cmd.arg("-c").arg("core.autocrlf=false");
    // Fail stalled HTTPS operations instead of holding SyncLock indefinitely.
    cmd.arg("-c").arg("http.lowSpeedLimit=1000");
    cmd.arg("-c").arg("http.lowSpeedTime=30");

    if let Some(tok) = token {
        if !tok.is_empty() {
            // Pass ephemeral auth header via environment (Git >= 2.31) so the token never appears in argv.
            let encoded = base64_encode(format!("x-access-token:{tok}").as_bytes());
            cmd.env("GIT_CONFIG_COUNT", "1");
            cmd.env("GIT_CONFIG_KEY_0", "http.extraheader");
            cmd.env("GIT_CONFIG_VALUE_0", format!("AUTHORIZATION: basic {encoded}"));
        }
    }

    #[cfg(target_os = "windows")]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    cmd
}

fn stderr_or_stdout(out: &Output) -> String {
    let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
    let raw = if !err.is_empty() {
        err
    } else {
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    redact_sensitive_text(&raw)
}

fn sanitize_branch_segment(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('-');
    if trimmed.is_empty() {
        "host".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Minimal standard Base64 encoder for ephemeral GitHub HTTPS Basic auth headers.
pub(crate) fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;

        out.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::atomic_write_str;
    use chrono::{DateTime, TimeZone, Utc};
    use tempfile::TempDir;

    struct FixedClock(DateTime<Utc>);
    impl Clock for FixedClock {
        fn now(&self) -> DateTime<Utc> {
            self.0
        }
    }

    fn init_bare_remote(dir: &Path) -> String {
        let mut cmd = base_git_command(None);
        cmd.arg("init").arg("--bare").arg(dir);
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "{}", stderr_or_stdout(&out));
        dir.to_string_lossy().to_string()
    }

    #[test]
    fn bare_repo_sync_offline_queue_and_rebase_recovery() {
        let tmp = TempDir::new().unwrap();
        let bare_path = tmp.path().join("remote.git");
        let remote_url = init_bare_remote(&bare_path);

        let vault_a = GitEngine::new(tmp.path().join("vault_a"));
        let vault_b = GitEngine::new(tmp.path().join("vault_b"));
        let clock = FixedClock(Utc.with_ymd_and_hms(2026, 12, 16, 8, 0, 0).unwrap());

        // 1. Vault A pushes initial commit to bare remote.
        vault_a.ensure_initialized("main", Some(&remote_url)).unwrap();
        atomic_write_str(&vault_a.vault_dir().join("note.md"), "line1\n").unwrap();
        assert!(vault_a.commit_all("init note").unwrap());
        assert_eq!(vault_a.push("main", None).unwrap(), PushOutcome::Pushed);

        // 2. Vault B clones/pulls from bare remote.
        vault_b.ensure_initialized("main", Some(&remote_url)).unwrap();
        assert_eq!(
            vault_b.pull_rebase("main", "linux-box", &clock, None).unwrap(),
            PullOutcome::UpToDateOrPulled
        );
        assert_eq!(
            std::fs::read_to_string(vault_b.vault_dir().join("note.md")).unwrap(),
            "line1\n"
        );

        // 3. Offline simulation: break remote URL on Vault A -> commit still succeeds, push returns OfflineOrFailed.
        vault_a
            .set_remote_origin(&tmp.path().join("nonexistent_remote.git").to_string_lossy())
            .unwrap();
        atomic_write_str(&vault_a.vault_dir().join("note.md"), "from_windows\n").unwrap();
        assert!(vault_a.commit_all("offline windows edit").unwrap());
        assert!(matches!(
            vault_a.push("main", None).unwrap(),
            PushOutcome::OfflineOrFailed(_)
        ));

        // Restore remote URL on Vault A and push diverging commit from Vault B first to force rebase conflict!
        atomic_write_str(&vault_b.vault_dir().join("note.md"), "from_linux\n").unwrap();
        assert!(vault_b.commit_all("linux edit").unwrap());
        assert_eq!(vault_b.push("main", None).unwrap(), PushOutcome::Pushed);

        vault_a.set_remote_origin(&remote_url).unwrap();
        let outcome = vault_a
            .pull_rebase("main", "Win-PC", &clock, None)
            .unwrap();
        match outcome {
            PullOutcome::RebaseRecovered { backup_branch } => {
                assert_eq!(backup_branch, "backup/win-pc-20261216T080000Z");
                // Verify backup branch exists in git refs!
                let check = vault_a
                    .run_git(&["show-ref", "--verify", &format!("refs/heads/{backup_branch}")], None)
                    .unwrap();
                assert!(check.status.success());
            }
            other => panic!("expected RebaseRecovered, got {other:?}"),
        }

        // Main branch in Vault A is clean and matches remote `from_linux`.
        assert_eq!(
            std::fs::read_to_string(vault_a.vault_dir().join("note.md")).unwrap(),
            "from_linux\n"
        );
        assert!(!vault_a.recent_commits(5).unwrap().is_empty());
    }

    #[test]
    fn clone_or_init_preserves_lf_even_when_global_autocrlf_is_true() {
        let tmp = TempDir::new().unwrap();
        let fake_gitconfig = tmp.path().join("global.gitconfig");
        std::fs::write(&fake_gitconfig, "[core]\n\tautocrlf = true\n").unwrap();

        let bare_path = tmp.path().join("remote.git");
        let remote_url = init_bare_remote(&bare_path);

        let vault_a = GitEngine::new(tmp.path().join("vault_a"));
        vault_a.ensure_initialized("main", Some(&remote_url)).unwrap();
        atomic_write_str(&vault_a.vault_dir().join("lf.md"), "line1\nline2\n").unwrap();
        assert!(vault_a.commit_all("seed lf").unwrap());
        assert_eq!(vault_a.push("main", None).unwrap(), PushOutcome::Pushed);

        let cloned_dir = tmp.path().join("vault_cloned");
        let vault_b = GitEngine::new(&cloned_dir);
        // Simulate Git for Windows default global autocrlf=true via -c override on a direct check.
        let mut clone_cmd = base_git_command(None);
        clone_cmd
            .env("GIT_CONFIG_GLOBAL", &fake_gitconfig)
            .arg("clone")
            .arg("--branch")
            .arg("main")
            .arg("--single-branch")
            .arg(&remote_url)
            .arg(&cloned_dir);
        let out = clone_cmd.output().unwrap();
        assert!(out.status.success(), "{}", stderr_or_stdout(&out));
        vault_b.ensure_initialized("main", Some(&remote_url)).unwrap();

        let raw = std::fs::read(cloned_dir.join("lf.md")).unwrap();
        assert_eq!(raw, b"line1\nline2\n", "git clone converted LF to CRLF");
    }
}
