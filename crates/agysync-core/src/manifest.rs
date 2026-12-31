use crate::config::{atomic_write_str, AppPaths};
use crate::error::{AgySyncError, Result};
use crate::models::{ManifestEntry, SyncState};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{BufReader, Read};
use std::path::Path;
use std::time::UNIX_EPOCH;

const SHA256_STREAM_BUF_BYTES: usize = 256 * 1024;

/// Compute lowercase hex SHA-256 digest of a byte slice.
pub fn sha256_bytes(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

/// Compute lowercase hex SHA-256 digest of a file on disk using streaming I/O (safe for multi-GB bundles).
pub fn sha256_file(path: &Path) -> Result<String> {
    let file = File::open(path).map_err(|e| AgySyncError::io_path(path, e))?;
    let mut reader = BufReader::with_capacity(SHA256_STREAM_BUF_BYTES, file);
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; SHA256_STREAM_BUF_BYTES];
    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|e| AgySyncError::io_path(path, e))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Build a `ManifestEntry` from canonical bytes and a unix timestamp.
pub fn manifest_entry_from_bytes(bytes: &[u8], modified_unix_secs: i64) -> ManifestEntry {
    ManifestEntry {
        sha256: sha256_bytes(bytes),
        size: bytes.len() as u64,
        modified_unix_secs,
    }
}

/// Read file modification time as Unix seconds (fallback 0 if unavailable).
pub fn file_mtime_unix_secs(path: &Path) -> i64 {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Load `~/.agysync/state.json`, returning defaults when absent.
pub fn load_state(paths: &AppPaths) -> Result<SyncState> {
    if !paths.state_file.exists() {
        return Ok(SyncState::default());
    }
    let raw = fs::read_to_string(&paths.state_file)
        .map_err(|e| AgySyncError::io_path(&paths.state_file, e))?;
    let clean = raw.trim_start_matches('\u{FEFF}').trim();
    if clean.is_empty() {
        return Ok(SyncState::default());
    }
    let state: SyncState = serde_json::from_str(clean)?;
    Ok(state)
}

/// Persist `~/.agysync/state.json` atomically.
pub fn save_state(paths: &AppPaths, state: &SyncState) -> Result<()> {
    let serialized = serde_json::to_string_pretty(state)?;
    atomic_write_str(&paths.state_file, &serialized)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::TrayHealth;
    use tempfile::TempDir;

    #[test]
    fn state_manifest_persists_atomically() {
        let dir = TempDir::new().unwrap();
        let paths = AppPaths::from_roots(
            dir.path().join("home"),
            dir.path().join("home/.gemini"),
            dir.path().join("home/.agysync"),
        );

        let mut state = load_state(&paths).unwrap();
        assert!(state.manifest.is_empty());

        state.health = TrayHealth::OfflineQueued;
        state.pending_remote_push = true;
        state.manifest.insert(
            "knowledge/test.md".to_string(),
            manifest_entry_from_bytes(b"hello world", 1_700_000_000),
        );

        save_state(&paths, &state).unwrap();
        let reloaded = load_state(&paths).unwrap();
        assert_eq!(reloaded, state);
        assert_eq!(
            reloaded.manifest["knowledge/test.md"].sha256,
            sha256_bytes(b"hello world")
        );

        // Verify UTF-8 BOM tolerance (e.g., Windows PowerShell 5.1 Set-Content -Encoding UTF8)
        let with_bom = format!("\u{FEFF}{}", serde_json::to_string(&state).unwrap());
        fs::write(&paths.state_file, with_bom.as_bytes()).unwrap();
        let reloaded_bom = load_state(&paths).unwrap();
        assert_eq!(reloaded_bom, state);
    }
}
